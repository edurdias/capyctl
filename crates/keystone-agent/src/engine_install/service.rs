//! SPEC §15.3 / ADR 0044 §§3–5: host-local durable installation admission.
//! Installation never writes profiles, grants approvals, or deploys a model.
use super::{
    safe_fs::Directory, Cancellation, Error, HttpInputs, Job, Lock, ResourceObservation, State,
    Usage, Worker,
};
use crate::host_admin::{self, HostAdminError, Target};
use keystone_config::engine_install::{
    self as spec, HostFacts, InstallPlan, Limits, Mode, Platform, PythonAvailable,
};
use keystone_config::install_settings::InstallSettings;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::BTreeSet,
    io::{Read, Seek, SeekFrom, Write},
    os::unix::fs::MetadataExt,
    path::{Component, Path, PathBuf},
    sync::Arc,
    time::Duration,
};

const MAX_BLOB: u64 = 16 << 20;
const MAX_CHUNK: usize = 16 << 10;
const MAX_FILES: usize = 128;
const MAX_PLAN: u64 = 16 << 20;
const UNINSTALL_INVENTORY: &str = "uninstall-inventory.json";
// The host's authenticated staging area is independently bounded; it is not
// part of an installation receipt's worker-owned disk_bytes.
const MAX_STAGING_BYTES: u64 = 256 << 20;
const MAX_STAGING_ENTRIES: usize = 8192;
const INLINE_RESULT_BYTES: usize = 48 << 10;
const DEFAULT_LIST_LIMIT: usize = 64;
const MAX_LIST_LIMIT: usize = 128;

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
enum Request {
    Upload {
        digest: String,
        offset: u64,
        hex: String,
        complete: bool,
    },
    Preview {
        spec_digest: String,
        #[serde(default)]
        files: Vec<FileRef>,
    },
    Resolve {
        #[serde(default)]
        digest: Option<String>,
        #[serde(default)]
        operation_id: Option<String>,
        #[serde(default)]
        spec_digest: Option<String>,
        #[serde(default)]
        files: Option<Vec<FileRef>>,
    },
    ReadResult {
        digest: String,
        offset: u64,
    },
    Start {
        #[serde(default)]
        operation_id: Option<String>,
        #[serde(default)]
        digest: String,
        confirm_name: String,
        #[serde(default)]
        spec_digest: Option<String>,
        #[serde(default)]
        files: Option<Vec<FileRef>>,
    },
    Status {
        operation_id: String,
    },
    Cancel {
        operation_id: String,
    },
    List {
        #[serde(default)]
        after_operation_id: Option<String>,
        #[serde(default)]
        limit: Option<usize>,
    },
    Capacity,
    UninstallPreview {
        operation_id: String,
    },
    Uninstall {
        operation_id: String,
        #[serde(default)]
        digest: String,
        confirm_name: String,
    },
    ReconcileUninstall {
        operation_id: String,
        digest: String,
    },
}
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct FileRef {
    path: String,
    digest: String,
}
#[derive(Clone, Serialize, Deserialize)]
struct Preview {
    host_id: String,
    operation_id: String,
    spec_digest: String,
    files: Vec<FileRef>,
    plan: InstallPlan,
    digest: String,
}
#[derive(Serialize, Deserialize)]
struct Tombstone {
    host_id: String,
    operation_id: String,
    directory: PathBuf,
    digest: String,
}

/// ADR 0044 §5 / SPEC §15.3: host completion evidence, not a sandbox boundary.
/// Only the live successful worker continuation writes this retained record.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Completion {
    host_id: String,
    preview_digest: String,
    preview_sha256: String,
    identity: keystone_config::registration::InstallReceipt,
    output: String,
    output_sha256: String,
}

#[derive(Serialize, Deserialize)]
struct UninstallConsent {
    digest: String,
    worker_digest: String,
    denied: bool,
    #[serde(default)]
    resume: bool,
}

#[derive(Serialize, Deserialize)]
struct RemovalIntent {
    digest: String,
    owner: Option<super::RemovalOwner>,
    parent_marker: Option<[u8; 16]>,
}

const PARENT_MARKER: &str = ".uninstall-root-id";

/// Called under the install-root lock before the first unlink. A persistent
/// marker distinguishes a renumbered mount from an empty mount point.
fn removal_parent_marker(parent: &Directory) -> super::Result<[u8; 16]> {
    let path = Path::new(PARENT_MARKER);
    match parent.read(path, 16) {
        Ok(bytes) => bytes
            .try_into()
            .map_err(|_| Error::refuse("uninstall_root_changed")),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let id = ulid::Ulid::new().to_bytes();
            parent.write(path, &id)?;
            Ok(id)
        }
        Err(e) => Err(e.into()),
    }
}

fn removal_intent(snapshot: &Directory) -> super::Result<Option<RemovalIntent>> {
    let bytes = match snapshot.read(Path::new("uninstall-intent"), 4096) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    // Earlier hosts saved only the confirmation. Without root identity the
    // original job and receipt checks must still pass before removing bytes.
    let intent: RemovalIntent = if bytes.starts_with(b"{") {
        serde_json::from_slice(&bytes)?
    } else {
        RemovalIntent {
            digest: String::from_utf8(bytes).map_err(|_| Error::refuse("outcome_unknown"))?,
            owner: None,
            parent_marker: None,
        }
    };
    sha(&intent.digest).map_err(|_| Error::refuse("outcome_unknown"))?;
    Ok(Some(intent))
}

fn interrupted(host: &str, operation: &str) -> Value {
    json!({"operation_id":operation,"host_id":host,"state":"outcome_unknown","charged":true,"uninstall_pending":true})
}
impl Tombstone {
    fn publish(&self, dir: &Directory, snapshot: &Directory) -> super::Result<()> {
        let parent = Directory::open(
            self.directory
                .parent()
                .ok_or_else(|| Error::refuse("invalid_receipt_ownership"))?,
        )
        .map_err(Error::missing("uninstall_root_changed"))?;
        let intent = removal_intent(snapshot)?.ok_or_else(|| Error::refuse("outcome_unknown"))?;
        if let Some(owner) = intent.owner {
            let current = parent.identity()?;
            // Device renumbering never authorizes deletion. For absence only,
            // the retained marker can identify the same parent across mounts.
            let same_parent = match intent.parent_marker {
                Some(id) => {
                    owner.parent.same_inode_and_birth(current)
                        && parent
                            .read(Path::new(PARENT_MARKER), id.len() as u64)
                            .is_ok_and(|bytes| bytes == id)
                }
                None => owner.parent.matches(current),
            };
            if !same_parent {
                return Err(Error::refuse("uninstall_root_changed"));
            }
        }
        if !parent.absent(Path::new(
            self.directory
                .file_name()
                .ok_or_else(|| Error::refuse("invalid_receipt_ownership"))?,
        ))? {
            return Err(Error::refuse("outcome_unknown"));
        }
        // The full host-only listing lives only as long as this installation.
        snapshot.remove_file_if_present(Path::new(UNINSTALL_INVENTORY))?;
        dir.write_json(
            &PathBuf::from(format!("tombstones/{}.json", self.operation_id)),
            self,
        )?;
        Ok(())
    }

    fn value(&self) -> Value {
        json!({"host_id":self.host_id,"operation_id":self.operation_id,"state":"uninstalled","charged":false,"disk_bytes":0,"uninstalled":true})
    }
}
fn tombstone(dir: &Directory, host_id: &str, operation: &str) -> super::Result<Option<Tombstone>> {
    super::token(operation)?;
    let bytes = match dir.read(&PathBuf::from(format!("tombstones/{operation}.json")), 4096) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let tombstone: Tombstone = serde_json::from_slice(&bytes)?;
    if tombstone.operation_id != operation || tombstone.host_id != host_id {
        return Err(Error::refuse("operation_conflict"));
    }
    match std::fs::symlink_metadata(&tombstone.directory) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Some(tombstone)),
        Err(e) => Err(e.into()),
        Ok(_) => Err(Error::refuse("outcome_unknown")),
    }
}

const PYTHON_UNAVAILABLE: &str = "python_unavailable: supply both an exact Python version and an absolute interpreter path (engine_install.python in the role document, --install-python-version and --install-python-executable, or KEYSTONE_INSTALL_PYTHON_VERSION and KEYSTONE_INSTALL_PYTHON_EXECUTABLE)";

/// Explicit operator facts only: no Python, package, namespace, or cgroup probe.
/// The worker independently measures these facts at confirmed execution.
pub fn host_facts(
    env: &dyn Fn(&str) -> Option<String>,
    install: &InstallSettings,
) -> Result<HostFacts, HostAdminError> {
    facts(env, install).map_err(admin_error)
}
/// Registration uses the same host-selected root as installation admission.
pub(crate) fn registration_root() -> super::Result<PathBuf> {
    let env = |key: &str| std::env::var(key).ok();
    Ok(root_facts(&env)?.1)
}

fn root_facts(env: &dyn Fn(&str) -> Option<String>) -> super::Result<(PathBuf, PathBuf)> {
    let unavailable = || Error::refuse("install_root_unavailable");
    let home = env("HOME")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .ok_or_else(unavailable)?;
    if !home.is_absolute() || home.parent().is_none() {
        return Err(unavailable());
    }
    let home = home.canonicalize().map_err(|_| unavailable())?;
    let metadata = std::fs::symlink_metadata(&home)?;
    if !metadata.is_dir() || metadata.uid() != unsafe { libc::geteuid() } || home.parent().is_none()
    {
        return Err(unavailable());
    }
    let data = env("XDG_DATA_HOME")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".local/share"));
    let install_root = directory_destination(&data.join("keystone/engine-installs"))?;
    if !install_root.starts_with(&home) || install_root == home {
        return Err(unavailable());
    }
    Ok((home, install_root))
}
fn facts(
    env: &dyn Fn(&str) -> Option<String>,
    install: &InstallSettings,
) -> super::Result<HostFacts> {
    let (home, install_root) = root_facts(env)?;
    // Owner rule 2026-09-25: the values the role resolved (flag > environment > YAML).
    let python = match (&install.python_version, &install.python_executable) {
        (Some(version), Some(executable)) if executable.is_absolute() => Some(PythonAvailable {
            version: version.clone(),
            executable: executable.clone(),
        }),
        (None, None) => None,
        _ => return Err(Error::refuse(PYTHON_UNAVAILABLE)),
    };
    let tool_directories = install.tool_directories.clone();
    Ok(HostFacts {
        platform: Platform {
            os: std::env::consts::OS.into(),
            arch: std::env::consts::ARCH.into(),
        },
        python,
        policy: Limits {
            memory: 12 << 30,
            swap: 0,
            cpus: 2,
            timeout: 3600,
            disk: 30 << 30,
            processes: 256,
        },
        cgroup_available: super::limits::delegation_available(),
        // Availability here means read-only prerequisites; strict start still
        // verifies actual namespace confinement before accepting the digest.
        strict_sandbox_available: super::inputs::sandbox_prerequisites_available(),
        install_root,
        home,
        tool_directories,
        allowed_mirror_origins: Vec::new(),
    })
}
fn directory_destination(path: &Path) -> super::Result<PathBuf> {
    if !path.is_absolute() || path.components().any(|c| c == Component::ParentDir) {
        return Err(Error::refuse("install_root_unavailable"));
    }
    let mut ancestor = path;
    let mut missing = Vec::new();
    loop {
        match std::fs::symlink_metadata(ancestor) {
            Ok(_) => {
                let mut resolved = ancestor.canonicalize()?;
                if !resolved.is_dir() {
                    return Err(Error::refuse("install_root_unavailable"));
                }
                for name in missing.into_iter().rev() {
                    resolved.push(name);
                }
                return Ok(resolved);
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                missing.push(
                    ancestor
                        .file_name()
                        .ok_or_else(|| Error::refuse("install_root_unavailable"))?,
                );
                ancestor = ancestor
                    .parent()
                    .ok_or_else(|| Error::refuse("install_root_unavailable"))?;
            }
            Err(e) => return Err(e.into()),
        }
    }
}
fn admin_error(error: Error) -> HostAdminError {
    // A file that vanished after validation is not proof an operation never
    // ran. Keep the fence and do not expose an unclassified ENOENT as advice.
    if matches!(&error, Error::Io(e) if e.kind() == std::io::ErrorKind::NotFound) {
        return host_admin::error(
            "outcome_unknown",
            "Installation evidence is unavailable; inspect the same operation on its host.",
        );
    }
    let message = error.to_string();
    let detail = match &error {
        Error::Spec(error) => error.0.as_str(),
        _ => message.as_str(),
    };
    let reason = detail.split(':').next().unwrap_or("");
    let code = match reason {
        "confirmation_stale" => "confirmation_stale",
        "confirmation_required" => "confirmation_required",
        "operation_conflict" => "operation_conflict",
        "operation_not_found" => "operation_not_found",
        "install_root_unavailable" => "install_root_unavailable",
        "python_unavailable" | "interpreter_unavailable" => "python_unavailable",
        "git_version_unsupported" => "git_version_unsupported",
        "installation_in_use" => "installation_in_use",
        "usage_unavailable" => "usage_unavailable",
        "uninstall_preflight_failed" => "uninstall_preflight_failed",
        "invalid_complete_receipt" | "invalid_install_receipt" => "invalid_install_receipt",
        "uninstall_inventory_limit" => "uninstall_inventory_limit",
        "uninstall_mount_boundary" => "uninstall_mount_boundary",
        "uninstall_root_changed" => "uninstall_root_changed",
        "uninstall_interrupted" => "uninstall_interrupted",
        "input_staging_full" => "input_staging_full",
        "input_staging_busy" => "input_staging_busy",
        "outcome_unknown" => "outcome_unknown",
        "result_limit" => "result_limit",
        "result_digest_mismatch" => "result_digest_mismatch",
        "invalid_result_offset" => "invalid_result_offset",
        "invalid_list_limit" => "invalid_list_limit",
        "upload_digest_mismatch" => "upload_digest_mismatch",
        "upload_offset_mismatch" => "upload_offset_mismatch",
        "upload_limit" | "input_limit" => "input_limit",
        "invalid_operation_id" => "invalid_operation_id",
        "insufficient_memory_headroom" => "insufficient_memory_headroom",
        "insufficient_disk_headroom" => "insufficient_disk_headroom",
        "install_root_busy" | "operation_busy" => "installation_busy",
        _ if matches!(&error, Error::Io(_) | Error::Json(_)) => "outcome_unknown",
        _ => "invalid_engine_install",
    };
    host_admin::error(code, message)
}

/// Uninstall deliberately has no authority in the unprivileged request body.
pub async fn execute(
    target: &Target,
    host_id: &str,
    request: Value,
    install: &InstallSettings,
) -> Result<Value, HostAdminError> {
    dispatch(target, host_id, request, None, None, install).await
}
/// The role supplies its authoritative profile/process/deployment usage ledger.
pub async fn execute_with_usage(
    target: &Target,
    host_id: &str,
    request: Value,
    usage: Usage,
    install: &InstallSettings,
) -> Result<Value, HostAdminError> {
    dispatch(target, host_id, request, Some(usage), None, install).await
}

/// Supply a trusted resource observation without changing installation consent.
/// `None` keeps the live host/cgroup memory and filesystem readings.
/// `install` is what the role resolved at start; each request checks it.
pub async fn execute_observed(
    target: &Target,
    host_id: &str,
    request: Value,
    usage: Option<Usage>,
    observation: Option<ResourceObservation>,
    install: &InstallSettings,
) -> Result<Value, HostAdminError> {
    dispatch(target, host_id, request, usage, observation, install).await
}
async fn dispatch(
    target: &Target,
    host_id: &str,
    request: Value,
    usage: Option<Usage>,
    observation: Option<ResourceObservation>,
    install: &InstallSettings,
) -> Result<Value, HostAdminError> {
    let request: Request = serde_json::from_value(request)
        .map_err(|e| host_admin::error("invalid_engine_install", e.to_string()))?;
    if matches!(
        &request,
        Request::UninstallPreview { .. } | Request::Uninstall { .. }
    ) && usage.is_none()
    {
        return Err(host_admin::error(
            "usage_unavailable",
            "uninstall requires authoritative host usage",
        ));
    }
    let env = |key: &str| std::env::var(key).ok();
    let host = host_facts(&env, install)?;
    let value = handle(target, host_id, host, request, usage.as_ref(), observation)
        .await
        .map_err(admin_error)?;
    result_envelope(target, value).map_err(admin_error)
}
fn state(target: &Target) -> super::Result<Directory> {
    let dir = Directory::create_all(&target.state_dir.join("engine-install-service"))?;
    for name in [
        "uploads",
        "blobs",
        "previews",
        "digests",
        "tombstones",
        "results",
    ] {
        dir.create_dir(Path::new(name))?;
    }
    // Never rename a lock inode: concurrent initializers must lock the same file.
    match dir.create_new_file(Path::new(".staging.lock")) {
        Ok(file) => file.sync_all()?,
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e.into()),
    }
    Ok(dir)
}
fn staging_lock(dir: &Directory) -> super::Result<Lock> {
    Lock::acquire(dir, Path::new(".staging.lock"), true)?
        .ok_or_else(|| Error::refuse("input_staging_busy"))
}
fn admission_lock(snapshot: &Directory) -> super::Result<Lock> {
    Lock::acquire(snapshot, Path::new(".start.lock"), true)?
        .ok_or_else(|| Error::refuse("operation_busy"))
}
fn staging_budget(dir: &Directory, added_bytes: u64, added_entries: usize) -> super::Result<()> {
    // ADR 0044 §4: transfer scratch expires, but operation consent, admission
    // locks and tombstones never do: they are restart/accounting evidence.
    for name in ["uploads", "blobs", "results"] {
        dir.prune_expired(Path::new(name), Duration::from_secs(24 * 60 * 60))?;
    }
    // Authority metadata is retained outside the transient staging cap and is
    // still included in input_disk_bytes and observed filesystem headroom.
    // Expire no-job payloads only while holding their admission lock.
    for entry in dir.entries_under(Path::new("previews"), false, false)? {
        if !entry.path.ends_with("/preview.json") {
            continue;
        }
        let path = Path::new(&entry.path);
        let file = dir.open_file(path)?;
        if file.metadata()?.modified()?.elapsed().unwrap_or_default()
            < Duration::from_secs(24 * 60 * 60)
        {
            continue;
        }
        let snapshot = dir.open_directory(path.parent().unwrap())?;
        let Some(_lock) = Lock::acquire(&snapshot, Path::new(".start.lock"), true)? else {
            continue;
        };
        let preview: Preview =
            serde_json::from_slice(&snapshot.read(Path::new("preview.json"), MAX_PLAN)?)?;
        match std::fs::symlink_metadata(&preview.plan.destination) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                snapshot.write(Path::new("abandoned"), preview.operation_id.as_bytes())?;
                match snapshot.remove(Path::new("inputs")) {
                    Ok(()) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => return Err(e.into()),
                }
            }
            Err(e) => return Err(e.into()),
            Ok(metadata) if metadata.is_dir() => {
                let executor = worker(preview.plan.host.clone(), None)?;
                let job = executor.inspect(&preview.operation_id)?;
                if super::process::terminal(job.state) && !job.charged {
                    match snapshot.remove(Path::new("inputs")) {
                        Ok(()) => {}
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                        Err(e) => return Err(e.into()),
                    }
                }
            }
            Ok(_) => {}
        }
    }
    let mut entries = 0usize;
    let mut bytes = 0u64;
    for name in ["uploads", "blobs", "results", "previews"] {
        let files = dir.entries_under(Path::new(name), false, false)?;
        for entry in files {
            if name == "previews" && !entry.path.contains("/inputs/") {
                continue;
            }
            entries = entries.saturating_add(1);
            // Include conservative per-file allocation/metadata headroom.
            let allocated = dir.open_file(Path::new(&entry.path))?.metadata()?.blocks() * 512;
            bytes = bytes
                .saturating_add(entry.bytes.max(allocated))
                .saturating_add(4096);
        }
    }
    if entries.saturating_add(added_entries) > MAX_STAGING_ENTRIES
        || bytes.saturating_add(added_bytes) > MAX_STAGING_BYTES
    {
        return Err(Error::refuse("input_staging_full"));
    }
    Ok(())
}
fn with_staging(mut value: Value, dir: &Directory) -> super::Result<Value> {
    value["input_disk_bytes"] = json!(dir.disk_bytes()?);
    value["input_disk_coverage"] = json!("All host-local service uploads, retained snapshots, result cache and metadata; separate from installation job disk_bytes");
    Ok(value)
}
struct ResultBuffer {
    bytes: Vec<u8>,
    exceeded: bool,
}
impl Write for ResultBuffer {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if self.bytes.len().saturating_add(bytes.len()) > MAX_BLOB as usize {
            self.exceeded = true;
            return Err(std::io::Error::other("result_limit"));
        }
        self.bytes.extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}
fn result_envelope(target: &Target, mut value: Value) -> super::Result<Value> {
    // A diagnostic tail must not force terminal status through the staging
    // lock/cache: ledger settlement depends on receiving that status.
    let bytes = loop {
        let mut buffer = ResultBuffer {
            bytes: Vec::new(),
            exceeded: false,
        };
        if let Err(error) = serde_json::to_writer(&mut buffer, &value) {
            return Err(if buffer.exceeded {
                Error::refuse("result_limit")
            } else {
                error.into()
            });
        }
        if buffer.bytes.len() <= INLINE_RESULT_BYTES {
            return Ok(value);
        }
        if let Some(Value::String(tail)) = value.get_mut("log_tail") {
            if !tail.is_empty() {
                // Halve at a whole-line boundary. Total work stays linear in
                // the bounded tail, including worst-case JSON escaping.
                let middle = tail.len() / 2;
                let cut = tail.as_bytes()[middle..]
                    .iter()
                    .position(|byte| *byte == b'\n')
                    .map_or(tail.len(), |offset| middle + offset + 1);
                tail.replace_range(..cut, "");
                value["log_tail_truncated"] = json!(true);
                continue;
            }
        }
        break buffer.bytes;
    };
    let dir = state(target)?;
    let _staging = staging_lock(&dir)?;
    let hash = super::digest(&bytes);
    let path = PathBuf::from(format!("results/{hash}"));
    match dir.open_file(&path) {
        Ok(file) => {
            let (observed, length) = super::hash_file(file, MAX_BLOB, &|| Ok(()))?;
            if observed != hash || length != bytes.len() as u64 {
                return Err(Error::refuse("result_digest_mismatch"));
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            staging_budget(&dir, bytes.len() as u64 + 4096, 1)?;
            immutable(&dir, &path, &bytes)?;
        }
        Err(e) => return Err(e.into()),
    }
    Ok(json!({"result_digest":hash,"result_bytes":bytes.len()}))
}
fn read_result(dir: &Directory, digest: &str, offset: u64) -> super::Result<Value> {
    let hash = sha(digest)?;
    let mut file = dir.open_file(&PathBuf::from(format!("results/{hash}")))?;
    let total = file.metadata()?.len();
    if total > MAX_BLOB || offset > total {
        return Err(Error::refuse("invalid_result_offset"));
    }
    let length = (total - offset).min(MAX_CHUNK as u64) as usize;
    let mut bytes = vec![0; length];
    file.seek(SeekFrom::Start(offset))?;
    file.read_exact(&mut bytes)?;
    let next = offset + length as u64;
    Ok(
        json!({"hex":hex::encode(bytes),"offset":offset,"next_offset":next,"total":total,"complete":next == total}),
    )
}

fn sha(value: &str) -> super::Result<&str> {
    let value = value.strip_prefix("sha256:").unwrap_or(value);
    if value.len() != 64
        || !value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return Err(Error::refuse("invalid_input_digest"));
    }
    Ok(value)
}
fn upload(
    dir: &Directory,
    hash: &str,
    offset: u64,
    encoded: &str,
    complete: bool,
) -> super::Result<Value> {
    let hash = sha(hash)?;
    if encoded.len() > MAX_CHUNK * 2 || offset > MAX_BLOB {
        return Err(Error::refuse("upload_limit"));
    }
    let chunk = hex::decode(encoded).map_err(|_| Error::refuse("invalid_upload_hex"))?;
    if offset.saturating_add(chunk.len() as u64) > MAX_BLOB {
        return Err(Error::refuse("upload_limit"));
    }
    let blob = PathBuf::from(format!("blobs/{hash}"));
    let path = PathBuf::from(format!("uploads/{hash}"));
    let _lock = staging_lock(dir)?;
    match dir.read(&blob, MAX_BLOB) {
        Ok(bytes) => {
            if super::digest(&bytes) != hash {
                return Err(Error::refuse("upload_digest_mismatch"));
            }
            let end = offset as usize + chunk.len();
            if end > bytes.len() || bytes[offset as usize..end] != chunk {
                return Err(Error::refuse("upload_offset_mismatch"));
            }
            return Ok(json!({"digest":hash,"offset":bytes.len(),"complete":true}));
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    staging_budget(
        dir,
        MAX_CHUNK as u64 + if complete { MAX_BLOB } else { 0 } + 3 * 4096,
        3,
    )?;
    let mut file = match dir.create_new_file(&path) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => dir.open_file_write(&path)?,
        Err(e) => return Err(e.into()),
    };
    let length = file.metadata()?.len();
    if length > MAX_BLOB || offset > length {
        return Err(Error::refuse("upload_offset_mismatch"));
    }
    file.seek(SeekFrom::Start(offset))?;
    // ADR 0044 §4: a torn final write may overlap the retried chunk. Verify
    // every existing byte before appending only the missing suffix.
    let overlap = (length - offset).min(chunk.len() as u64) as usize;
    let mut existing = vec![0; overlap];
    file.read_exact(&mut existing)?;
    if existing != chunk[..overlap] {
        return Err(Error::refuse("upload_offset_mismatch"));
    }
    file.write_all(&chunk[overlap..])?;
    file.sync_all()?;
    let length = file.metadata()?.len();
    if complete {
        let bytes = dir.read(&path, MAX_BLOB)?;
        if super::digest(&bytes) != hash {
            return Err(Error::refuse("upload_digest_mismatch"));
        }
        dir.write(&blob, &bytes)?;
    }
    Ok(json!({"digest":hash,"offset":length,"complete":complete}))
}
fn immutable(dir: &Directory, path: &Path, bytes: &[u8]) -> super::Result<()> {
    // Exclusive admission prevents replacing any previously retained input.
    // Atomic publication syncs both the complete bytes and their parent entry.
    let _exclusive = dir.create_new_file(path)?;
    dir.write(path, bytes)?;
    Ok(())
}
fn blob(dir: &Directory, hash: &str) -> super::Result<Vec<u8>> {
    let hash = sha(hash)?;
    let bytes = dir.read(&PathBuf::from(format!("blobs/{hash}")), MAX_BLOB)?;
    if super::digest(&bytes) != hash {
        return Err(Error::refuse("upload_digest_mismatch"));
    }
    Ok(bytes)
}
fn external_digest(preview: &Preview) -> String {
    host_admin::confirmation_digest(
        "keystone.engine-install.service.v1",
        &json!({"host_id":preview.host_id,"operation_id":preview.operation_id,"spec_digest":preview.spec_digest,"files":preview.files,"worker_plan_digest":preview.plan.digest}),
    )
}
fn plan_value(preview: &Preview) -> super::Result<Value> {
    let mut value = serde_json::to_value(&preview.plan)?;
    value["operation_id"] = json!(preview.operation_id);
    value["host_id"] = json!(preview.host_id);
    value["digest"] = json!(preview.digest);
    Ok(value)
}
fn snapshot_path(target: &Target, operation: &str) -> PathBuf {
    target
        .state_dir
        .join("engine-install-service/previews")
        .join(operation)
}
fn open_snapshot(target: &Target, operation: &str) -> super::Result<Directory> {
    super::token(operation)?;
    Directory::open(&snapshot_path(target, operation))
        .map_err(Error::missing("operation_not_found"))
}

fn load_preview(
    target: &Target,
    dir: &Directory,
    host_id: &str,
    operation: Option<&str>,
    digest: Option<&str>,
) -> super::Result<Preview> {
    let digest = digest
        .map(|value| {
            spec::normalize_confirmation_digest(value)
                .ok_or_else(|| Error::refuse("confirmation_required"))
        })
        .transpose()?;
    let digest = digest.as_deref();
    let indexed;
    let operation = if let Some(operation) = operation {
        operation
    } else {
        let hash = sha(digest.ok_or_else(|| Error::refuse("confirmation_required"))?)?;
        indexed = String::from_utf8(
            dir.read(&PathBuf::from(format!("digests/{hash}")), 128)
                .map_err(Error::missing("confirmation_stale"))?,
        )
        .map_err(|_| Error::refuse("invalid_preview"))?;
        &indexed
    };
    let snapshot = open_snapshot(target, operation)?;
    read_preview(&snapshot, host_id, operation, digest)
}

fn read_preview(
    snapshot: &Directory,
    host_id: &str,
    operation: &str,
    digest: Option<&str>,
) -> super::Result<Preview> {
    let preview: Preview = serde_json::from_slice(
        &snapshot
            .read(Path::new("preview.json"), MAX_PLAN)
            .map_err(Error::missing("confirmation_stale"))?,
    )?;
    if preview.operation_id != operation
        || preview.host_id != host_id
        || external_digest(&preview) != preview.digest
        || digest.is_some_and(|d| d != preview.digest)
    {
        return Err(Error::refuse("confirmation_stale"));
    }
    Ok(preview)
}

// ADR 0044 §3: both pre-admission resolution and start check the uploaded
// bytes, not the normalized spec in the worker plan.
fn check_submitted_inputs(
    preview: &Preview,
    spec_digest: Option<&str>,
    files: Option<Vec<FileRef>>,
) -> super::Result<()> {
    let (digest, mut files) = match (spec_digest, files) {
        (None, None) => return Ok(()), // Digest-only consent uses the retained snapshot.
        (Some(digest), Some(files)) => (digest, files),
        _ => return Err(Error::refuse("confirmation_stale")),
    };
    if sha(digest).ok() == Some(preview.spec_digest.as_str()) && files.len() == preview.files.len()
    {
        files.sort_unstable_by(|a, b| a.path.cmp(&b.path));
        if files.iter().zip(&preview.files).all(|(file, retained)| {
            file.path == retained.path && sha(&file.digest).ok() == Some(retained.digest.as_str())
        }) {
            return Ok(());
        }
    }
    Err(Error::refuse("confirmation_stale"))
}

fn verified_snapshot(target: &Target, preview: &Preview) -> super::Result<spec::VerifiedSpec> {
    let path = snapshot_path(target, &preview.operation_id).join("inputs");
    let dir = Directory::open(&path).map_err(Error::missing("confirmation_stale"))?;
    let spec_bytes = dir
        .read(Path::new("engine.yaml"), MAX_BLOB)
        .map_err(Error::missing("confirmation_stale"))?;
    if super::digest(&spec_bytes) != preview.spec_digest {
        return Err(Error::refuse("confirmation_stale"));
    }
    for file in &preview.files {
        if super::digest(
            &dir.read(Path::new(&file.path), MAX_BLOB)
                .map_err(Error::missing("confirmation_stale"))?,
        ) != file.digest
        {
            return Err(Error::refuse("confirmation_stale"));
        }
    }
    Ok(spec::load(&path.join("engine.yaml"))?)
}

fn output_name(plan: &InstallPlan) -> &'static str {
    match plan.spec.build.backend {
        spec::Backend::PythonWheel => "venv",
        spec::Backend::Cmake | spec::Backend::NativeArchive => "prefix",
    }
}

fn output_digest(
    directory: &Directory,
    output: &str,
    check: &dyn Fn() -> std::io::Result<()>,
) -> super::Result<String> {
    super::manifest_digest(
        &directory.entries_under_controlled(Path::new(output), false, true, check)?,
        check,
    )
}

fn publish_completion(
    target: &Target,
    preview: &Preview,
    job: &Job,
    receipt_sha256: &str,
    output_sha256: &str,
) -> super::Result<()> {
    if job.state != State::Installed {
        return Err(Error::refuse("invalid_install_receipt"));
    }
    let root = &preview.plan.host.install_root;
    if job.operation_id != preview.operation_id
        || job.directory != root.join(&preview.operation_id)
        || job.directory != preview.plan.destination
        || job.spec_digest != preview.plan.spec_digest
        || job.plan_digest != preview.plan.digest
        || job.charged
        || job.spawn_pending
    {
        return Err(Error::refuse("invalid_install_receipt"));
    }
    let output = output_name(&preview.plan);
    let completion = Completion {
        host_id: preview.host_id.clone(),
        preview_digest: preview.digest.clone(),
        preview_sha256: super::digest(&serde_json::to_vec(preview)?),
        identity: keystone_config::registration::InstallReceipt {
            operation_id: job.operation_id.clone(),
            directory: job.directory.clone(),
            spec_digest: job.spec_digest.clone(),
            plan_digest: job.plan_digest.clone(),
            receipt_sha256: receipt_sha256.into(),
        },
        output: output.into(),
        output_sha256: output_sha256.into(),
    };
    let snapshot = Directory::open(&snapshot_path(target, &job.operation_id))?;
    immutable(
        &snapshot,
        Path::new("completion.json"),
        &serde_json::to_vec(&completion)?,
    )
}

/// ADR 0044 §5: retained identity/path checks do not read output contents.
/// Never reconstruct completion evidence from a restarted worker's journal.
pub(crate) fn check_registration(
    target: &Target,
    root: &Path,
    identity: &keystone_config::registration::InstallReceipt,
    output: &Path,
) -> super::Result<()> {
    super::token(&identity.operation_id)?;
    if identity.directory != root.join(&identity.operation_id) {
        return Err(Error::refuse("invalid_install_receipt"));
    }
    let snapshot = Directory::open(&snapshot_path(target, &identity.operation_id))?;
    let preview: Preview =
        serde_json::from_slice(&snapshot.read(Path::new("preview.json"), MAX_PLAN)?)?;
    let completion: Completion =
        serde_json::from_slice(&snapshot.read(Path::new("completion.json"), 16 << 10)?)?;
    if preview.operation_id != identity.operation_id
        || preview.plan.destination != identity.directory
        || preview.plan.host.install_root != root
        || preview.plan.spec_digest != identity.spec_digest
        || preview.plan.digest != identity.plan_digest
        || external_digest(&preview) != preview.digest
        || completion.identity != *identity
        || completion.host_id != preview.host_id
        || completion.preview_digest != preview.digest
        || completion.preview_sha256 != super::digest(&serde_json::to_vec(&preview)?)
        || completion.output != output_name(&preview.plan)
        || output != identity.directory.join(&completion.output)
        || completion.output_sha256.len() != 64
        || !completion
            .output_sha256
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    {
        return Err(Error::refuse("invalid_install_receipt"));
    }
    for marker in [
        snapshot_path(target, &identity.operation_id).join("uninstall-intent"),
        target
            .state_dir
            .join("engine-install-service/tombstones")
            .join(format!("{}.json", identity.operation_id)),
    ] {
        match std::fs::symlink_metadata(marker) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            _ => return Err(Error::refuse("invalid_install_receipt")),
        }
    }
    Ok(())
}

/// SPEC §15.3 / ADR 0044 §5: exactly one whole-output measurement, while
/// holding the engines lock, observing the add request's remaining budget.
pub(crate) fn verify_registration(
    target: &Target,
    root: &Path,
    identity: &keystone_config::registration::InstallReceipt,
    output: &Path,
    check: &dyn Fn() -> std::io::Result<()>,
) -> super::Result<()> {
    check()?;
    check_registration(target, root, identity, output)?;
    let snapshot = Directory::open(&snapshot_path(target, &identity.operation_id))?;
    let completion: Completion =
        serde_json::from_slice(&snapshot.read(Path::new("completion.json"), 16 << 10)?)?;
    if completion.output_sha256
        != output_digest(
            &Directory::open(&identity.directory)?,
            &completion.output,
            check,
        )?
    {
        return Err(Error::refuse("invalid_install_receipt"));
    }
    check()?;
    Ok(())
}
fn preview(
    target: &Target,
    dir: &Directory,
    host_id: &str,
    mut host: HostFacts,
    spec_digest: String,
    mut files: Vec<FileRef>,
) -> super::Result<Value> {
    if files.len() > MAX_FILES {
        return Err(Error::refuse("input_limit"));
    }
    let spec_digest = sha(&spec_digest)?.to_owned();
    let bytes = blob(dir, &spec_digest)?;
    let document = spec::parse(
        std::str::from_utf8(&bytes).map_err(|_| Error::refuse("invalid_spec_encoding"))?,
    )?;
    let mut paths = BTreeSet::new();
    for file in &mut files {
        spec::relative_path(&file.path)?;
        if file.path.len() > 4096 || file.path == "engine.yaml" || !paths.insert(file.path.clone())
        {
            return Err(Error::refuse("invalid_input_path"));
        }
        file.digest = sha(&file.digest)?.to_owned();
    }
    let expected: BTreeSet<_> = document
        .patches
        .iter()
        .map(|p| p.path.clone())
        .chain(document.lock.iter().map(|p| p.path.clone()))
        .collect();
    if paths != expected {
        return Err(Error::refuse("input_files_mismatch"));
    }
    files.sort_by(|a, b| a.path.cmp(&b.path));
    let mut inputs = Vec::with_capacity(files.len());
    let mut total = bytes.len() as u64;
    for file in &files {
        let bytes = blob(dir, &file.digest)?;
        total = total.saturating_add(bytes.len() as u64);
        if total > MAX_BLOB {
            return Err(Error::refuse("input_limit"));
        }
        inputs.push(bytes);
    }
    let _staging = staging_lock(dir)?;
    let added_entries = files
        .iter()
        .map(|file| Path::new(&file.path).components().count())
        .sum::<usize>()
        .saturating_add(6);
    staging_budget(
        dir,
        total
            .saturating_add(MAX_PLAN)
            .saturating_add(added_entries as u64 * 4096),
        added_entries,
    )?;
    // ADR 0044 §3: no destination/build effects before confirmation. Only the
    // private immutable input snapshot and its bound preview are retained.
    let operation_id = ulid::Ulid::new().to_string();
    let base = snapshot_path(target, &operation_id);
    let snapshot = Directory::create_all(&base)?;
    snapshot.create_dir(Path::new("inputs"))?;
    let input_dir = Directory::open(&base.join("inputs"))?;
    immutable(&input_dir, Path::new("engine.yaml"), &bytes)?;
    for (file, bytes) in files.iter().zip(inputs) {
        let path = Path::new(&file.path);
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            input_dir.create_dir(parent)?;
        }
        immutable(&input_dir, path, &bytes)?;
    }
    let verified = spec::load(&base.join("inputs/engine.yaml"))?;
    if document.install.mode != Mode::Strict {
        host.strict_sandbox_available = false;
    }
    let plan = spec::preview_for_operation(&verified, &host, &operation_id)?;
    let mut preview = Preview {
        host_id: host_id.into(),
        operation_id,
        spec_digest,
        files,
        plan,
        digest: String::new(),
    };
    preview.digest = external_digest(&preview);
    immutable(&snapshot, Path::new(".start.lock"), b"")?;
    immutable(
        &snapshot,
        Path::new("preview.json"),
        &serde_json::to_vec(&preview)?,
    )?;
    let hash = sha(&preview.digest)?;
    immutable(
        dir,
        &PathBuf::from(format!("digests/{hash}")),
        preview.operation_id.as_bytes(),
    )?;
    plan_value(&preview)
}
fn capacity(host: &HostFacts, observation: Option<ResourceObservation>) -> super::Result<Value> {
    use std::os::unix::ffi::OsStrExt;
    let sample = match observation {
        Some(sample) => sample,
        None => {
            let memory = std::fs::read_to_string("/proc/meminfo")?;
            let field = |name: &str| -> super::Result<u64> {
                memory
                    .lines()
                    .find_map(|line| line.strip_prefix(name))
                    .and_then(|line| line.split_whitespace().next())
                    .and_then(|value| value.parse::<u64>().ok())
                    .and_then(|value| value.checked_mul(1024))
                    .ok_or_else(|| Error::refuse("memory_headroom_unknown"))
            };
            let mut path = host.install_root.as_path();
            while !path.exists() {
                path = path
                    .parent()
                    .ok_or_else(|| Error::refuse("install_root_unavailable"))?;
            }
            let name = std::ffi::CString::new(path.as_os_str().as_bytes())
                .map_err(|_| Error::refuse("install_root_unavailable"))?;
            let mut stat = std::mem::MaybeUninit::<libc::statvfs>::uninit();
            if unsafe { libc::statvfs(name.as_ptr(), stat.as_mut_ptr()) } != 0 {
                return Err(std::io::Error::last_os_error().into());
            }
            let stat = unsafe { stat.assume_init() };
            ResourceObservation {
                memory_total: field("MemTotal:")?,
                memory_available: field("MemAvailable:")?,
                disk_available: stat.f_bavail.saturating_mul(stat.f_frsize),
            }
        }
    };
    let sampled_at_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|_| Error::refuse("capacity_clock_unavailable"))?
        .as_millis();
    let sampled_at_ms =
        i64::try_from(sampled_at_ms).map_err(|_| Error::refuse("capacity_clock_unavailable"))?;
    Ok(json!({
        "memory_total": sample.memory_total,
        "memory_available": sample.memory_available,
        "disk_available": sample.disk_available,
        "sampled_at_ms": sampled_at_ms,
    }))
}

fn worker(host: HostFacts, observation: Option<ResourceObservation>) -> super::Result<Worker> {
    let inputs = HttpInputs::with_mirror_origins(host.allowed_mirror_origins.clone())?;
    // S4's role reserves the authoritative build ledger before dispatch. The
    // worker retains its existing local headroom/journal accounting, not a new ledger.
    let worker = Worker::new(host, Arc::new(inputs), 0, 0);
    Ok(match observation {
        Some(sample) => worker.with_observation(sample),
        None => worker,
    })
}
async fn start(
    target: &Target,
    dir: &Directory,
    host_id: &str,
    mut executor: Worker,
    operation: Option<&str>,
    digest: &str,
    name: &str,
) -> super::Result<Value> {
    let preview = load_preview(target, dir, host_id, operation, Some(digest))?;
    let expected_name = serde_json::to_value(preview.plan.spec.engine)?;
    if expected_name.as_str() != Some(name) {
        return Err(Error::refuse("confirmation_required"));
    }
    let snapshot = open_snapshot(target, &preview.operation_id)?;
    let _admission = admission_lock(&snapshot)?;
    if removal_intent(&snapshot)?.is_some() {
        return Err(Error::refuse("operation_not_found"));
    }
    match snapshot.read(Path::new("abandoned"), 128) {
        Ok(_) => return Ok(abandoned_value(&preview)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    // ADR 0044 §4: reconnect finds the original destination even if host facts
    // subsequently changed. It cannot create a second operation or implicit retry.
    let existing = worker(preview.plan.host.clone(), executor.observation)?;
    if std::fs::symlink_metadata(&preview.plan.destination).is_ok() {
        let job = existing.reconcile(&preview.operation_id)?;
        if job.plan_digest != preview.plan.digest || job.spec_digest != preview.plan.spec_digest {
            return Err(Error::refuse("operation_conflict"));
        }
        return job_value(target, &existing, job, Some(&preview));
    }
    if preview.plan.mode != Mode::Strict {
        executor.host.strict_sandbox_available = false;
    }
    let worker = executor;
    let verified = verified_snapshot(target, &preview)?;
    // Stale consent is refused synchronously, before task creation or admission.
    let measured = worker.host_facts().await?;
    let fresh = spec::preview_for_operation(&verified, &measured, &preview.operation_id)
        .map_err(|_| Error::refuse("confirmation_stale"))?;
    if fresh.digest != preview.plan.digest {
        return Err(Error::refuse("confirmation_stale"));
    }
    spec::validate_tool_directories(&measured, unsafe { libc::geteuid() }, fresh.mode)?;
    let background = worker.clone();
    let operation = preview.operation_id.clone();
    let confirmed = preview.plan.digest.clone();
    let (send, mut receive) = tokio::sync::oneshot::channel();
    let completion_target = target.clone();
    let completion_preview = preview.clone();
    // Dropping a reply future does not abort this task. Journals, cancellation
    // requests and restart reconciliation remain owned by the existing worker.
    tokio::spawn(async move {
        let result = background
            .install_publishing(
                &operation,
                &verified,
                &confirmed,
                Cancellation::default(),
                move |job, evidence| {
                    // ADR 0044 §§4–5: only the live worker supplies these
                    // digests, and publication precedes terminal Installed.
                    publish_completion(
                        &completion_target,
                        &completion_preview,
                        job,
                        &evidence.receipt_sha256,
                        &evidence.output_manifest_sha256,
                    )
                },
            )
            .await
            .map(|(job, _)| job);
        let _ = send.send(result);
    });
    loop {
        // A directory alone is not admission evidence; require a valid journal.
        if let Ok(directory) = Directory::open(&preview.plan.destination) {
            if let Ok(job) = super::read_job(&directory) {
                super::validate_job(&preview.plan.destination, &preview.operation_id, &job)?;
                return job_value(target, &worker, job, Some(&preview));
            }
        }
        tokio::select! {
            result = &mut receive => {
                let job = result.map_err(|_| Error::refuse("worker_admission_failed"))??;
                return job_value(target, &worker, job, Some(&preview));
            }
            _ = tokio::time::sleep(Duration::from_millis(5)) => {}
        }
    }
}
/// Closed detail for M1: never return arbitrary tool output or journal text.
fn git_version_found(message: &str) -> &str {
    let found = message
        .strip_prefix("git_version_unsupported: found Git ")
        .and_then(|detail| detail.split_once(';').map(|(found, _)| found))
        .unwrap_or("unknown");
    if matches!(found, "unavailable" | "unknown")
        || found.len() <= 64
            && found.split('.').count() == 3
            && found
                .split('.')
                .all(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()))
    {
        found
    } else {
        "unknown"
    }
}

fn job_log(worker: &Worker, operation: &str, value: &mut Value) {
    if !matches!(
        value["state"].as_str(),
        Some("failed" | "cancelled" | "outcome_unknown")
    ) {
        return;
    }
    use keystone_adapters::engine_log::{read_tail_file, TailError, TAIL_DEFAULT_BYTES};
    let directory = worker.host.install_root.join(operation);
    // Build code owns this tree. Never follow a replaced directory or log link,
    // and never let diagnostic I/O prevent an authoritative status/settlement.
    let tail = match Directory::open(&directory)
        .and_then(|directory| directory.open_file(Path::new("build.log")))
    {
        Ok(file) => match file.metadata() {
            Ok(metadata) if metadata.nlink() == 1 => read_tail_file(file, TAIL_DEFAULT_BYTES),
            Ok(_) => Err(TailError::Unreadable("linked installation log".into())),
            Err(error) => Err(TailError::Unreadable(error.kind().to_string())),
        },
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Err(TailError::Missing),
        Err(error) => Err(TailError::Unreadable(error.kind().to_string())),
    };
    match tail {
        Ok(tail) => {
            value["log_status"] = json!("served");
            value["log_tail_truncated"] =
                json!(tail.truncated || super::log_truncated(tail.text.as_bytes()));
            value["log_tail"] = json!(tail.text);
        }
        Err(error) => {
            value["log_status"] = json!(match error {
                TailError::Missing => "missing",
                TailError::Raw => "raw",
                TailError::Unreadable(_) => "unreadable",
            });
        }
    }
}

fn job_value(
    target: &Target,
    worker: &Worker,
    job: Job,
    preview: Option<&Preview>,
) -> super::Result<Value> {
    let receipt = if job.state == State::Installed {
        let directory = Directory::open(&worker.host.install_root.join(&job.operation_id))
            .map_err(Error::missing("outcome_unknown"))?;
        let bytes = directory
            .read(Path::new("receipt.complete.json"), super::MAX_RECEIPT)
            .map_err(Error::missing("invalid_install_receipt"))?;
        Some((
            super::validate_complete(serde_json::from_slice(&bytes)?, &job)?,
            super::digest(&bytes),
        ))
    } else {
        None
    };
    // SPEC §15.3 / ADR 0044 §4: closed public summary, never serialize Job.
    // Free-form worker errors can contain host paths; expose only their code.
    let error = job.error.as_deref().map(|message| {
        let code = message.split(':').next().unwrap_or("");
        if !code.is_empty()
            && code.len() <= 128
            && code
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte == b'_')
        {
            code
        } else {
            "installation_failed"
        }
    });
    let mut value = json!({
        "operation_id":job.operation_id,"spec_digest":job.spec_digest,
        "plan_digest":job.plan_digest,"state":job.state,"limits":job.limits,
        "charged":job.charged,"disk_bytes":job.disk_bytes,"error":error,
        "git_version": if error == Some("git_version_unsupported") {
            Some(json!({
                "found":git_version_found(job.error.as_deref().unwrap_or("")),
                "required":"2.37.0",
            }))
        } else {
            None
        },
    });
    if matches!(
        job.state,
        State::Failed | State::Cancelled | State::OutcomeUnknown
    ) {
        if let Some(command) = &job.command {
            value["command"] = json!({
                "phase":command.phase,
                "program":super::diagnostic_program(&command.program),
                "exit_code":command.exit_code,
                "signal":command.signal,
            });
        }
        value["log_path"] = json!(worker
            .host
            .install_root
            .join(&job.operation_id)
            .join("build.log"));
    }
    if let Some(preview) = preview {
        value["digest"] = json!(preview.digest);
        value["host_id"] = json!(preview.host_id);
    }
    // ADR 0044 §5: only a complete successful receipt permits handoff. These
    // instructions grant nothing and never call registration or approval code.
    if let Some((receipt, receipt_sha256)) = receipt {
        // ADR 0044 §5: strict mode pre-creates both directories; existence
        // cannot identify which backend actually produced the installation.
        let plan: InstallPlan = serde_json::from_slice(
            &Directory::open(&job.directory)?.read(Path::new("plan.json"), MAX_PLAN)?,
        )?;
        let path = job.directory.join(match plan.spec.build.backend {
            spec::Backend::PythonWheel => "venv",
            spec::Backend::Cmake | spec::Backend::NativeArchive => "prefix",
        });
        let registration_available = preview.is_some_and(|preview| {
            let valid = || -> super::Result<()> {
                let identity = keystone_config::registration::InstallReceipt {
                    operation_id: job.operation_id.clone(),
                    directory: job.directory.clone(),
                    spec_digest: job.spec_digest.clone(),
                    plan_digest: job.plan_digest.clone(),
                    receipt_sha256,
                };
                check_registration(target, &preview.plan.host.install_root, &identity, &path)
            };
            valid().is_ok()
        });
        value["registration_available"] = json!(registration_available);
        if !registration_available {
            value["registration_unavailable_reason"] = json!("completion_record_unavailable");
        }
        if registration_available {
            let quoted = format!("'{}'", path.to_string_lossy().replace('\'', "'\\''"));
            let mut registration_name = if job.operation_id.len() <= 57 {
                format!("engine-{}", job.operation_id)
            } else {
                format!(
                    "engine-{}",
                    &super::digest(job.operation_id.as_bytes())[..57]
                )
            };
            registration_name.make_ascii_lowercase();
            value["registration_command"] = json!(format!(
                "keystone engine add {quoted} --name {registration_name}"
            ));
            value["registration_name"] = json!(registration_name);
            value["registration_command_scope"] = json!("installation_host");
            value["registration_instructions"] = json!("Run on the installation host with the installation role's UID and matching HOME, XDG_DATA_HOME, state directory and role configuration; do not switch to an administrator's identity or environment with bare sudo. engine add has no remote --host option. Registration and approval require separate confirmation; this suggested name is not reserved.");
            value["approvals_required"] = json!({
                "status":"Deployment-specific approvals are unknown until a deployment is selected.",
                "granted":false,
                "guidance":[
                    {"flag":"--approve-option","instruction":"Individually select each sensitive option required by the deployment."},
                    {"flag":"--approve-path","instruction":"Individually select each additional path required by the deployment."},
                    {"flag":"--approve-env","instruction":"Individually select each environment variable the deployment may set."},
                    {"flag":"--allow-remote-code","instruction":"Select only when the deployment requires remote code and the owner explicitly approves it."}
                ],
                "deployment_confirmation":"Required separately after registration and approval."
            });
        }
        value["receipt"] = json!({
            "summary":true,
            "schema_version":receipt.schema_version,
            "operation_id":receipt.operation_id,
            "spec_digest":receipt.spec_digest,
            "plan_digest":receipt.plan_digest,
            "lock_digest":receipt.lock_digest,
            "mode":receipt.mode,
            "result":receipt.result,
            "limits":receipt.limits,
            "build_log_sha256":receipt.build_log_sha256,
            "build_log_truncated":receipt.build_log_truncated,
            "manifest_entry_count":receipt.manifest.len(),
            "installed_package_count":receipt.installed_packages.len(),
            "input_count":receipt.inputs.len(),
            "toolchain_entry_count":receipt.toolchain.len(),
            "settings_count":receipt.settings.len(),
            "warning_count":receipt.warnings.len(),
            "warnings_truncated":!receipt.warnings.is_empty(),
        });
    }
    Ok(value)
}
async fn handle(
    target: &Target,
    host_id: &str,
    host: HostFacts,
    request: Request,
    usage: Option<&Usage>,
    observation: Option<ResourceObservation>,
) -> super::Result<Value> {
    if matches!(&request, Request::Capacity) {
        return capacity(&host, observation);
    }
    let cancel = matches!(&request, Request::Cancel { .. });
    let dir = state(target)?;
    let result = match request {
        Request::Upload {
            digest,
            offset,
            hex,
            complete,
        } => upload(&dir, &digest, offset, &hex, complete),
        Request::Preview { spec_digest, files } => {
            preview(target, &dir, host_id, host, spec_digest, files)
        }
        Request::Resolve {
            digest,
            operation_id,
            spec_digest,
            files,
        } => {
            let preview = load_preview(
                target,
                &dir,
                host_id,
                operation_id.as_deref(),
                digest.as_deref(),
            )?;
            check_submitted_inputs(&preview, spec_digest.as_deref(), files)?;
            let mut value = plan_value(&preview)?;
            // Trusted control transport only; HTTP never exposes resolve.
            value["directory"] = json!(preview.plan.destination);
            if let Some(intent) = removal_intent(&open_snapshot(target, &preview.operation_id)?)? {
                value["uninstall_claim"] = json!(intent.digest);
            }
            Ok(value)
        }
        Request::ReadResult { digest, offset } => return read_result(&dir, &digest, offset),
        Request::Start {
            operation_id,
            digest,
            confirm_name,
            spec_digest,
            files,
        } => {
            if spec_digest.is_some() || files.is_some() {
                let preview = load_preview(
                    target,
                    &dir,
                    host_id,
                    operation_id.as_deref(),
                    Some(&digest),
                )?;
                check_submitted_inputs(&preview, spec_digest.as_deref(), files)?;
            }
            start(
                target,
                &dir,
                host_id,
                worker(host, observation)?,
                operation_id.as_deref(),
                &digest,
                &confirm_name,
            )
            .await
        }
        Request::Status { operation_id } | Request::Cancel { operation_id } => {
            if let Some(tombstone) = tombstone(&dir, host_id, &operation_id)? {
                return with_staging(tombstone.value(), &dir);
            }
            let snapshot = open_snapshot(target, &operation_id)?;
            let preview = read_preview(&snapshot, host_id, &operation_id, None)?;
            let _admission = admission_lock(&snapshot)?;
            let worker = worker(preview.plan.host.clone(), observation)?;
            // SPEC §15.3 / ADR 0044 §4: only a host-verified end releases a
            // charge. Close admission durably before reporting never-started,
            // including recovery from a controller crash before sending start.
            let intent = removal_intent(&snapshot)?;
            match std::fs::symlink_metadata(&preview.plan.destination) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    if let Some(intent) = intent {
                        let removed = Tombstone {
                            host_id: host_id.into(),
                            operation_id: operation_id.clone(),
                            directory: preview.plan.destination.clone(),
                            digest: intent.digest,
                        };
                        removed.publish(&dir, &snapshot)?;
                        return with_staging(removed.value(), &dir);
                    }
                    snapshot.write(Path::new("abandoned"), operation_id.as_bytes())?;
                    return with_staging(abandoned_value(&preview), &dir);
                }
                Err(e) => return Err(e.into()),
                Ok(_) if intent.is_some() => {
                    return with_staging(interrupted(host_id, &operation_id), &dir)
                }
                Ok(_) => {}
            }
            let job = if cancel {
                worker.cancel(&operation_id).await?
            } else {
                worker.reconcile(&operation_id)?
            };
            let mut value = job_value(target, &worker, job, Some(&preview))?;
            job_log(&worker, &operation_id, &mut value);
            value["uninstall_pending"] = json!(false);
            Ok(value)
        }
        Request::List {
            after_operation_id,
            limit,
        } => {
            let limit = limit.unwrap_or(DEFAULT_LIST_LIMIT);
            if limit == 0 || limit > MAX_LIST_LIMIT {
                return Err(Error::refuse("invalid_list_limit"));
            }
            if let Some(after) = &after_operation_id {
                super::token(after)?;
            }
            let worker = worker(host, observation)?;
            // Retain only the requested page and one lookahead ID, not every
            // receipt (or its manifest) on a long-lived installation host.
            let mut operations = BTreeSet::new();
            match std::fs::read_dir(&worker.host.install_root) {
                Ok(entries) => {
                    for entry in entries {
                        let entry = entry?;
                        if !entry.file_type()?.is_dir() {
                            continue;
                        }
                        let operation = entry.file_name().to_string_lossy().into_owned();
                        if super::token(&operation).is_err() {
                            continue;
                        }
                        if after_operation_id
                            .as_ref()
                            .is_some_and(|after| operation <= *after)
                        {
                            continue;
                        }
                        operations.insert(operation);
                        if operations.len() > limit + 1 {
                            operations.pop_last();
                        }
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
            let has_more = operations.len() > limit;
            if has_more {
                operations.pop_last();
            }
            let next_operation_id = if has_more {
                operations.last().cloned()
            } else {
                None
            };
            let mut jobs = Vec::with_capacity(operations.len());
            for operation in operations {
                match Directory::open(&snapshot_path(target, &operation)) {
                    Ok(snapshot) if removal_intent(&snapshot)?.is_some() => {
                        jobs.push(interrupted(host_id, &operation));
                        continue;
                    }
                    Ok(_) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => return Err(e.into()),
                }
                let job = worker.reconcile(&operation)?;
                let preview = load_preview(target, &dir, host_id, Some(&operation), None).ok();
                jobs.push(job_value(target, &worker, job, preview.as_ref())?);
            }
            Ok(
                json!({"installations":jobs,"host_id":host_id,"next_operation_id":next_operation_id}),
            )
        }
        Request::Capacity => capacity(&host, observation),
        Request::ReconcileUninstall {
            operation_id,
            digest,
        } => reconcile_uninstall(target, &dir, host_id, &operation_id, &digest),
        Request::UninstallPreview { operation_id } => {
            let usage = usage
                .ok_or_else(|| Error::refuse("usage_unavailable"))?
                .clone();
            let target = target.clone();
            let host_id = host_id.to_owned();
            tokio::task::spawn_blocking(move || -> super::Result<Value> {
                let snapshot = open_snapshot(&target, &operation_id)?;
                let _admission = admission_lock(&snapshot)?;
                let intent = removal_intent(&snapshot)?;
                let stored = read_preview(&snapshot, &host_id, &operation_id, None)?;
                let executor = worker(stored.plan.host, observation)?;
                let directory = super::job_directory(&executor.host, &operation_id);
                let local = host_admin::installed_usage(&target, &operation_id, &directory)
                    .map_err(|error| Error::refuse(format!("usage_unavailable: {error}")))?;
                let mut usage = usage;
                usage.registered_profiles.extend(local);
                let plan = executor.preview_removal(&operation_id, &usage, intent.as_ref().and_then(|i| i.owner.as_ref()))?;
                // ADR 0044 §5: fresh deletion consent is distinct from a
                // previously revoked/queued request, even for identical bytes.
                let digest = format!(
                    "sha256:{}",
                    super::digest(&serde_json::to_vec(&(
                        "keystone.engine-uninstall.confirm.v1",
                        &operation_id,
                        &plan.digest,
                        ulid::Ulid::new().to_string(),
                    ))?)
                );
                snapshot.write_json(Path::new(UNINSTALL_INVENTORY), &plan.files)?;
                // Bound even a tree with a million top-level directories. All
                // paths remain available in the exact, digest-identified file.
                let mut directories = Vec::new();
                let mut directory_count = 0usize;
                let mut total_bytes = 0u64;
                for entry in &plan.files {
                    total_bytes += entry.bytes;
                    if let Some(name) = entry.path.strip_suffix('/').filter(|s| !s.contains('/')) {
                        if directories.len() < 16 {
                            directories.push(name);
                        }
                        directory_count += 1;
                    }
                }
                let consent = UninstallConsent {
                    digest: digest.clone(),
                    worker_digest: plan.digest,
                    denied: false,
                    resume: intent.is_some(),
                };
                snapshot.write(
                    Path::new("uninstall-preview.json"),
                    &serde_json::to_vec(&consent)?,
                )?;
                Ok(json!({
                    "operation_id":operation_id, "digest":digest,
                    "entry_count":plan.files.len(), "total_bytes":total_bytes,
                    "top_level_directories":directories, "top_level_directory_count":directory_count,
                    "receipt_sha256":plan.owner.receipt_sha256, "inventory_sha256":plan.inventory_sha256,
                    "inventory_path":snapshot_path(&target, &operation_id).join(UNINSTALL_INVENTORY)
                }))
            })
            .await
            .map_err(|_| Error::refuse("outcome_unknown"))?
        }
        Request::Uninstall {
            operation_id,
            digest,
            confirm_name,
        } => {
            let digest = spec::normalize_confirmation_digest(&digest)
                .ok_or_else(|| Error::refuse("confirmation_required"))?
                .into_owned();
            if operation_id != confirm_name {
                return Err(Error::refuse("confirmation_required"));
            }
            let usage = usage
                .ok_or_else(|| Error::refuse("usage_unavailable"))?
                .clone();
            let target = target.clone();
            let host_id = host_id.to_owned();
            tokio::task::spawn_blocking(move || -> super::Result<Value> {
                let dir = state(&target)?;
                // ADR 0044 §5 / ADR 0018: serialize the final local profile read
                // and byte deletion with registration publication. No await occurs
                // while this shared engines/custom-engines lock is held.
                let _registration = keystone_config::registration::lock_engines_for(
                    &target.engines,
                    host_admin::service_owner(&target),
                )
                .map_err(|e| Error::refuse(format!("usage_unavailable: {}", e.detail)))?;
                if let Some(tombstone) = tombstone(&dir, &host_id, &operation_id)? {
                    if spec::normalize_confirmation_digest(&tombstone.digest).as_deref()
                        != Some(digest.as_str())
                    {
                        return Err(Error::refuse("confirmation_stale"));
                    }
                    return with_staging(tombstone.value(), &dir);
                }
                let snapshot = open_snapshot(&target, &operation_id)?;
                let _admission = admission_lock(&snapshot)?;
                let stored = read_preview(&snapshot, &host_id, &operation_id, None)?;
                let worker = worker(stored.plan.host, observation)?;
                let directory = super::job_directory(&worker.host, &operation_id);
                let local = host_admin::installed_usage(&target, &operation_id, &directory)
                    .map_err(|e| Error::refuse(format!("usage_unavailable: {e}")))?;
                if !local.is_empty() {
                    return Err(Error::refuse("installation_in_use"));
                }
                let intent = removal_intent(&snapshot)?;
                let mut consent: UninstallConsent =
                    match snapshot.read(Path::new("uninstall-preview.json"), MAX_PLAN) {
                        Ok(bytes) => serde_json::from_slice(&bytes)?,
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                            return Err(Error::refuse("confirmation_stale"));
                        }
                        Err(error) => return Err(error.into()),
                    };
                if intent.is_some() != consent.resume
                    || spec::normalize_confirmation_digest(&consent.digest).as_deref()
                        != Some(digest.as_str())
                    || consent.denied
                {
                    return Err(Error::refuse("confirmation_stale"));
                }
                // All usage, identity and digest checks precede this checkpoint;
                // it survives even if the first unlinks remove the on-tree journal.
                let prior_owner = intent.as_ref().and_then(|i| i.owner.as_ref());
                consent.denied = true;
                worker.remove_confirmed(
                    &operation_id,
                    &consent.worker_digest,
                    &usage,
                    prior_owner,
                    |owner, parent| {
                        let _staging = staging_lock(&dir)?;
                        staging_budget(&dir, 16 * 1024, 3)?;
                        snapshot.write_json(Path::new("uninstall-preview.json"), &consent)?;
                        if prior_owner.is_none() {
                            snapshot.write_json(
                                Path::new("uninstall-intent"),
                                &RemovalIntent {
                                    digest: intent
                                        .as_ref()
                                        .map_or_else(|| digest.clone(), |i| i.digest.clone()),
                                    owner: Some(owner.clone()),
                                    parent_marker: Some(removal_parent_marker(parent)?),
                                },
                            )?;
                        }
                        Ok(())
                    },
                )?;
                // Publish only after verified deletion, outside the removed receipt
                // directory, so a lost reply can settle the role's uninstall fence.
                let tombstone = Tombstone {
                    host_id,
                    operation_id,
                    directory,
                    digest,
                };
                tombstone.publish(&dir, &snapshot)?;
                Ok(tombstone.value())
            })
            .await
            .map_err(|_| Error::refuse("outcome_unknown"))?
        }
    };
    with_staging(result?, &dir)
}

fn reconcile_uninstall(
    target: &Target,
    dir: &Directory,
    host_id: &str,
    operation: &str,
    digest: &str,
) -> super::Result<Value> {
    let digest = spec::normalize_confirmation_digest(digest)
        .ok_or_else(|| Error::refuse("confirmation_stale"))?;
    let snapshot = open_snapshot(target, operation)?;
    let preview = read_preview(&snapshot, host_id, operation, None)?;
    let Some(_admission) = Lock::acquire(&snapshot, Path::new(".start.lock"), true)? else {
        // A controller timeout cannot cancel a dispatched host operation.
        // Return its administration slot now; the inspector owns retries.
        return Ok(json!({
            "operation_id":operation,"host_id":host_id,"digest":digest,
            "state":"pending","charged":true,"uninstall_pending":true,
        }));
    };
    if let Some(removed) = tombstone(dir, host_id, operation)? {
        return Ok(removed.value());
    }
    if let Some(intent) = removal_intent(&snapshot)? {
        match std::fs::symlink_metadata(&preview.plan.destination) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let removed = Tombstone {
                    host_id: host_id.into(),
                    operation_id: operation.into(),
                    directory: preview.plan.destination,
                    digest: intent.digest,
                };
                removed.publish(dir, &snapshot)?;
                return Ok(removed.value());
            }
            Err(error) => return Err(error.into()),
            Ok(_) => {
                return Ok(json!({
                    "operation_id":operation,"host_id":host_id,"digest":digest,
                    "state":"outcome_unknown","charged":true,"uninstall_pending":true,
                }))
            }
        }
    }
    // SPEC §15.3 / ADR 0044 §4: absence of intent alone is not end evidence:
    // a delayed request may not have reached this lock yet. Revoke its exact
    // nonce-bound consent before releasing the controller's durable fence.
    match snapshot.read(Path::new("uninstall-preview.json"), MAX_PLAN) {
        Ok(bytes) => {
            let mut consent: UninstallConsent = serde_json::from_slice(&bytes)?;
            if spec::normalize_confirmation_digest(&consent.digest).as_deref()
                == Some(digest.as_ref())
            {
                consent.denied = true;
                snapshot.write(
                    Path::new("uninstall-preview.json"),
                    &serde_json::to_vec(&consent)?,
                )?;
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    Ok(json!({
        "operation_id":operation,"host_id":host_id,"digest":digest,
        "state":"retained","charged":false,"uninstall_pending":false,
    }))
}

fn abandoned_value(preview: &Preview) -> Value {
    json!({
        "operation_id": preview.operation_id,
        "host_id": preview.host_id,
        "digest": preview.digest,
        "directory": preview.plan.destination,
        "state": "cancelled",
        "charged": false,
        "disk_bytes": 0,
        "uninstall_pending": false,
        "error": "never_started",
    })
}

#[cfg(test)]
#[path = "service_tests.rs"]
pub(crate) mod tests;
