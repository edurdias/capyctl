//! SPEC §§4.2, 15.3 / ADR 0044: confirmed user-local builds, never registration.
mod archive;
mod inputs;
mod limits;
mod process;
pub(crate) mod safe_fs;
pub mod service;
#[cfg(test)]
mod tests;

pub use inputs::{HttpInputs, InputProvider, LocalInputs};
use keystone_config::engine_install::{
    self as spec, Backend, HostFacts, InstallPlan, Invocation, Limits, Mode, VerifiedSpec,
};
pub use safe_fs::Entry as ManifestEntry;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs::File,
    io::Read,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{0}")]
    Refused(String),
    #[error("installation I/O: {0}")]
    Io(#[from] std::io::Error),
    /// Unlike Refused, this may follow an unlink. Keep the host intent/fence.
    #[error("uninstall_inventory_limit: {0}; removal may be partial")]
    RemovalLimit(std::io::Error),
    #[error("{0}; removal may be partial")]
    RemovalMount(std::io::Error),
    #[error("uninstall_interrupted: {0}; preview the remaining files before confirming again")]
    RemovalInterrupted(std::io::Error),
    #[error("installation document: {0}")]
    Spec(#[from] spec::InstallError),
    #[error("installation journal: {0}")]
    Json(#[from] serde_json::Error),
}
impl Error {
    fn refuse(message: impl Into<String>) -> Self {
        Self::Refused(message.into())
    }

    fn missing(reason: &'static str) -> impl FnOnce(std::io::Error) -> Self {
        move |error| match error.kind() {
            std::io::ErrorKind::NotFound => Self::refuse(reason),
            _ => Self::Io(error),
        }
    }

    fn uninstall_preflight(self) -> Self {
        match self {
            Self::Refused(_) => self,
            Self::Io(e) if e.kind() == std::io::ErrorKind::NotFound => {
                Self::refuse("uninstall_preflight_failed")
            }
            _ => Self::refuse(format!("uninstall_preflight_failed: {self}")),
        }
    }
}
pub type Result<T, E = Error> = std::result::Result<T, E>;

/// Live, worker-computed completion evidence; never reconstructed from a journal.
#[derive(Debug)]
pub struct CompletionEvidence {
    pub receipt_sha256: String,
    pub output_manifest_sha256: String,
}
fn digest(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    Planned,
    Downloading,
    Building,
    Installed,
    Failed,
    Cancelled,
    OutcomeUnknown,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InputObservation {
    pub origin: String,
    pub identity: String,
    pub expected_sha256: Option<String>,
    pub observed_sha256: String,
    pub hash_coverage: String,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InstalledPackage {
    pub name: String,
    pub version: String,
    pub origin: Option<String>,
    pub sha256: Option<String>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Receipt {
    pub schema_version: u32,
    pub operation_id: String,
    pub spec_digest: String,
    pub plan_digest: String,
    pub lock_digest: Option<String>,
    pub mode: Mode,
    pub limits: Limits,
    pub warnings: Vec<String>,
    pub inputs: Vec<InputObservation>,
    pub installed_packages: Vec<InstalledPackage>,
    pub toolchain: BTreeMap<String, String>,
    pub manifest: Vec<ManifestEntry>,
    pub build_log_sha256: String,
    #[serde(default)]
    pub build_log_truncated: bool,
    pub result: State,
    pub settings: BTreeMap<String, String>,
}

/// Closed command context, never argv or environment values.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CommandPhase {
    PrerequisiteCheck,
    SourcePreparation,
    Build,
    OutputInspection,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CommandDiagnostic {
    pub phase: CommandPhase,
    pub program: String,
    pub exit_code: Option<i32>,
    pub signal: Option<i32>,
}

fn diagnostic_program(program: &str) -> String {
    let name = Path::new(program)
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| {
            !name.is_empty()
                && name.len() <= 128
                && name
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"._-+".contains(&byte))
        })
        .unwrap_or("unknown");
    keystone_adapters::engine_log::LogRedactor::new().redact(name)
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Job {
    pub schema_version: u32,
    pub operation_id: String,
    pub spec_digest: String,
    pub plan_digest: String,
    pub directory: PathBuf,
    pub home: PathBuf,
    pub state: State,
    pub limits: Limits,
    pub charged: bool,
    pub disk_bytes: u64,
    pub error: Option<String>,
    pub process: Option<process::Identity>,
    pub owner: process::Identity,
    pub spawn_pending: bool,
    #[serde(default)]
    pub scope: Option<limits::ScopeIdentity>,
    #[serde(default)]
    pub command: Option<CommandDiagnostic>,
}
#[derive(Clone, Default)]
pub struct Cancellation(Arc<AtomicBool>);
impl Cancellation {
    pub fn cancel(&self) {
        self.0.store(true, Ordering::Release);
    }
}

/// A trusted caller's resource sample, separate from immutable install consent.
/// Without an injected sample, admission reads current host/cgroup headroom.
#[derive(Clone, Copy, Debug)]
pub struct ResourceObservation {
    pub memory_total: u64,
    pub memory_available: u64,
    pub disk_available: u64,
}

/// The caller supplies current host policy and separate deployment commitments.
/// Neither a spec nor an installation grants registration or launch authority.
#[derive(Clone)]
pub struct Worker {
    host: HostFacts,
    inputs: Arc<dyn InputProvider>,
    reserve: u64,
    deployment_commitments: u64,
    observation: Option<ResourceObservation>,
}
impl Worker {
    pub fn new(
        host: HostFacts,
        inputs: Arc<dyn InputProvider>,
        reserve: u64,
        deployment_commitments: u64,
    ) -> Self {
        Self {
            host,
            inputs,
            reserve,
            deployment_commitments,
            observation: None,
        }
    }
    pub fn with_observation(mut self, observation: ResourceObservation) -> Self {
        self.observation = Some(observation);
        self
    }

    /// Remeasure facts without importing any engine or invoking metadata hooks.
    /// Pure S2 preview still executes nothing; this execution-side measurement
    /// is deliberately separate from it.
    pub async fn host_facts(&self) -> Result<HostFacts> {
        let mut host = self.host.clone();
        host.platform = spec::Platform {
            os: std::env::consts::OS.into(),
            arch: std::env::consts::ARCH.into(),
        };
        let home = std::fs::symlink_metadata(&host.home)
            .map_err(|_| Error::refuse("install_root_unavailable"))?;
        if !home.is_dir() || home.uid() != unsafe { libc::geteuid() } {
            return Err(Error::refuse("install_root_unavailable"));
        }
        // SPEC §15.3 / ADR 0044 §2: even prerequisite probes must not create
        // cgroups or temporary directories before the confirmed source Git gate.
        host.cgroup_available = limits::delegation_available();
        host.strict_sandbox_available =
            host.strict_sandbox_available && inputs::sandbox_prerequisites_available();
        if let Some(python) = &mut host.python {
            let mut command = tokio::process::Command::new(&python.executable);
            command
                .args([
                    "-I",
                    "-S",
                    "-B",
                    "-c",
                    "import sys; print('.'.join(map(str,sys.version_info[:3])))",
                ])
                .env_clear()
                .env("PATH", "/usr/bin:/bin")
                .stdin(std::process::Stdio::null())
                .kill_on_drop(true);
            let output = tokio::time::timeout(Duration::from_secs(5), command.output())
                .await
                .map_err(|_| Error::refuse("interpreter_measurement_timeout"))?
                .map_err(|_| Error::refuse("interpreter_unavailable: provide the declared exact user-local Python interpreter"))?;
            if !output.status.success() || output.stdout.len() > 128 {
                return Err(Error::refuse("interpreter_unavailable"));
            }
            python.version = String::from_utf8_lossy(&output.stdout).trim().into();
        }
        Ok(host)
    }

    /// Repeated requests inspect the same immutable operation; no implicit retry.
    pub async fn install(
        &self,
        operation: &str,
        verified: &VerifiedSpec,
        confirmed: &str,
        cancellation: Cancellation,
    ) -> Result<Job> {
        self.install_with_completion(operation, verified, confirmed, cancellation)
            .await
            .map(|(job, _)| job)
    }

    /// ADR 0044 §4: only this call's successful execution/publication is fresh
    /// completion evidence; an existing journal is never equivalent.
    pub async fn install_with_completion(
        &self,
        operation: &str,
        verified: &VerifiedSpec,
        confirmed: &str,
        cancellation: Cancellation,
    ) -> Result<(Job, Option<CompletionEvidence>)> {
        self.install_publishing(operation, verified, confirmed, cancellation, |_, _| Ok(()))
            .await
    }

    // ADR 0044 §§4–5: the role's durable completion publication is part of
    // success, not a detached continuation after the terminal journal.
    async fn install_publishing(
        &self,
        operation: &str,
        verified: &VerifiedSpec,
        confirmed: &str,
        cancellation: Cancellation,
        publish: impl FnOnce(&Job, &CompletionEvidence) -> Result<()> + Send + 'static,
    ) -> Result<(Job, Option<CompletionEvidence>)> {
        token(operation)?;
        // ADR 0044 §4: reconnect inspects the recorded operation before measuring
        // mutable host facts. A changed host must not hide an existing job.
        let directory = self.host.install_root.join(operation);
        if std::fs::symlink_metadata(&directory).is_ok() {
            let job = self.inspect(operation)?;
            if job.spec_digest != verified.spec_digest || job.plan_digest != confirmed {
                return Err(Error::refuse("operation_conflict"));
            }
            return Ok((job, None));
        }
        let host = self.host_facts().await?;
        let plan = spec::preview_for_operation(verified, &host, operation)?;
        if confirmed != plan.digest {
            return Err(Error::refuse("confirmation_stale"));
        }
        spec::validate_tool_directories(&host, unsafe { libc::geteuid() }, plan.mode)
            .map_err(|e| Error::refuse(e.to_string()))?;
        let root = root(&host)?;
        let _root_lock = Lock::acquire(&root, Path::new(".lock"), true)?
            .ok_or_else(|| Error::refuse("install_root_busy"))?;
        let relative = Path::new(operation);
        // Repeat lookup under the admission lock; another request may have won.
        if std::fs::symlink_metadata(&directory).is_ok() {
            let job = self.inspect(operation)?;
            if job.spec_digest != verified.spec_digest || job.plan_digest != confirmed {
                return Err(Error::refuse("operation_conflict"));
            }
            return Ok((job, None));
        }
        let mut charges = self.deployment_commitments;
        let mut disk_reservations = 0u64;
        for entry in std::fs::read_dir(&host.install_root)? {
            let entry = entry?;
            if !entry.file_type()?.is_dir() {
                continue;
            }
            // ADR 0044 §4: incomplete/unowned directories are uncertain evidence,
            // not globally blocking reservations. Never mutate or delete them.
            let Ok(dir) = safe_fs::Directory::open(&entry.path()) else {
                continue;
            };
            let Ok(job) = read_job(&dir) else {
                continue;
            };
            if validate_job(&entry.path(), &entry.file_name().to_string_lossy(), &job).is_err() {
                continue;
            }
            if job.charged {
                charges = charges.saturating_add(job.limits.memory);
                disk_reservations = disk_reservations
                    .saturating_add(job.limits.disk.saturating_sub(dir.disk_bytes()?));
            }
        }
        limits::headroom(
            self.reserve,
            charges,
            plan.limits.memory,
            self.observation.map(|sample| sample.memory_available),
        )?;
        limits::disk_headroom(
            &host.install_root,
            disk_reservations,
            plan.limits.disk,
            self.observation.map(|sample| sample.disk_available),
        )?;
        root.create_dir(relative)?;
        let dir = safe_fs::Directory::open(&directory)?;
        dir.write(Path::new(".lock"), b"")?;
        let _lock = Lock::acquire(&dir, Path::new(".lock"), true)?
            .ok_or_else(|| Error::refuse("operation_busy"))?;
        let mut job = Job {
            schema_version: 1,
            operation_id: operation.into(),
            spec_digest: plan.spec_digest.clone(),
            plan_digest: confirmed.into(),
            directory: directory.clone(),
            home: host.home.clone(),
            state: State::Planned,
            limits: plan.limits.clone(),
            charged: true,
            disk_bytes: 0,
            error: None,
            process: None,
            owner: process::Identity::read(std::process::id())?,
            spawn_pending: false,
            scope: None,
            command: None,
        };
        dir.write(Path::new("plan.json"), &serde_json::to_vec(&plan)?)?;
        persist(&dir, &job)?;
        drop(_root_lock);
        let mut scope = None;
        let mut runner = process::Runner {
            job: &mut job,
            dir: &dir,
            cancel: cancellation.0,
            lease: Some(_lock.0.clone()),
            deadline: Instant::now() + Duration::from_secs(plan.limits.timeout),
            scope: None,
            log: Vec::new(),
            last_output: Vec::new(),
        };
        let result = async {
            // SPEC §15.3 / ADR 0044 §2: measure the actual trusted-PATH Git
            // before creating a scope, staging any input or contacting a remote.
            let git_version = measure_source_git(&plan, &mut runner).await?;
            if host.cgroup_available {
                scope = Some(limits::Scope::create(
                    &limits::delegated_parent()
                        .ok_or_else(|| Error::refuse("confirmation_stale"))?,
                    operation,
                    &plan.limits,
                )?);
                runner.job.scope = scope
                    .as_ref()
                    .map(|scope| limits::ScopeIdentity::read(&scope.path))
                    .transpose()?;
                runner.scope = scope.as_ref().map(|scope| scope.path.clone());
                persist(&dir, runner.job)?;
            }
            let mut receipt = self.execute(verified, &plan, &mut runner).await?;
            if let Some(version) = git_version {
                receipt.toolchain.insert("source_git".into(), version);
            }
            receipt.result = State::Installed;
            let (bytes, evidence) = runner
                .blocking(move |control| {
                    let bytes = serde_json::to_vec(&receipt)?;
                    if bytes.len() as u64 > MAX_RECEIPT {
                        return Err(Error::refuse("receipt_limit"));
                    }
                    let receipt_sha256 = hash_bytes(&bytes, &|| control.check())?;
                    let output_manifest_sha256 =
                        manifest_digest(&receipt.manifest, &|| control.check())?;
                    Ok((
                        bytes,
                        CompletionEvidence {
                            receipt_sha256,
                            output_manifest_sha256,
                        },
                    ))
                })
                .await?;
            let retained = runner
                .blocking(|control| Ok(control.dir.disk_bytes_controlled(&|| control.check())?))
                .await?;
            if retained.saturating_add(bytes.len() as u64) > plan.limits.disk {
                return Err(Error::refuse("disk_limit"));
            }
            // A publication I/O failure may have happened after rename. Keep
            // output and charges until reconciliation can inspect the marker.
            dir.write(Path::new("receipt.complete.json"), &bytes)
                .map_err(|_| Error::refuse("outcome_unknown"))?;
            let mut completed_job = runner.job.clone();
            completed_job.state = State::Installed;
            completed_job.charged = false;
            runner
                .blocking(move |_| {
                    publish(&completed_job, &evidence)
                        .map_err(|_| Error::refuse("completion_record_unavailable"))?;
                    Ok(evidence)
                })
                .await
        }
        .await;
        let mut completion = None;
        match result {
            Ok(evidence) => {
                completion = Some(evidence);
                runner.job.state = State::Installed;
                runner.job.charged = false;
                runner.job.disk_bytes = dir.disk_bytes()?;
            }
            Err(error) => {
                let reason = error.to_string();
                // ADR 0044 §4: missing handoff evidence is not evidence of
                // live work; retain charges only while owned exit is unproven.
                let uncertain = reason == "outcome_unknown"
                    || runner
                        .job
                        .scope
                        .as_ref()
                        .is_some_and(|scope| scope.populated(operation).unwrap_or(true))
                    || runner.job.spawn_pending
                    || runner
                        .job
                        .process
                        .as_ref()
                        .is_some_and(tracked_process_present);
                runner.job.state = if uncertain {
                    State::OutcomeUnknown
                } else if reason == "cancelled" {
                    State::Cancelled
                } else {
                    State::Failed
                };
                runner.job.charged = uncertain;
                runner.job.error = Some(reason);
                let mut receipt = match dir.read(Path::new("receipt.incomplete.json"), 16 << 20) {
                    Ok(bytes) => serde_json::from_slice(&bytes)?,
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                        empty_receipt(&plan, runner.job)
                    }
                    Err(error) => return Err(error.into()),
                };
                receipt.result = runner.job.state;
                receipt.build_log_sha256 = digest(&runner.log);
                receipt.build_log_truncated = log_truncated(&runner.log);
                if inspect_reports(&dir, &mut receipt).is_err() {
                    receipt.warnings.push("Failure-time installer reports are incomplete; dependency hash coverage may be unknown.".into());
                }
                dir.write(
                    Path::new("receipt.incomplete.json"),
                    &serde_json::to_vec(&receipt)?,
                )?;
                if !uncertain {
                    cleanup(&dir)?;
                }
            }
        }
        dir.write(Path::new("build.log"), &runner.log)?;
        runner.job.disk_bytes = dir.disk_bytes()?;
        persist(&dir, runner.job)?;
        Ok((job, completion))
    }

    async fn execute(
        &self,
        verified: &VerifiedSpec,
        plan: &InstallPlan,
        runner: &mut process::Runner<'_>,
    ) -> Result<Receipt> {
        if plan.mode == Mode::Strict {
            runner.control()?.check()?;
            if !inputs::sandbox_available().await {
                return Err(Error::refuse("strict_sandbox_unavailable"));
            }
            runner.control()?.check()?;
        }
        for index in pip_index_urls(&plan.invocations)? {
            validate_index_addresses(index, &plan.host, runner).await?;
        }
        for name in [
            "downloads",
            "patches",
            "reports",
            "home",
            "tmp",
            "cache",
            "wheels",
        ] {
            runner.dir.create_dir(Path::new(name))?;
        }
        if plan.mode == Mode::Strict {
            for name in ["source", "venv", "build", "prefix"] {
                runner.dir.create_dir(Path::new(name))?;
            }
        }
        let mut receipt = empty_receipt(plan, runner.job);
        runner.dir.write(
            Path::new("receipt.incomplete.json"),
            &serde_json::to_vec(&receipt)?,
        )?;
        runner.job.state = State::Downloading;
        persist(runner.dir, runner.job)?;
        // Downloads are staged before any package metadata or upstream build executes.
        for download in &plan.downloads {
            let source = verified.document.source.as_ref().is_some_and(|s| {
                (s.git == download.origin && s.commit == download.identity)
                    || s.submodules
                        .iter()
                        .any(|m| m.git == download.origin && m.commit == download.identity)
            });
            // An unresolved index is data disclosed by the plan, not a wheel URL.
            let download_path = rebase_path(
                &download.destination,
                &plan.destination,
                &runner.job.directory,
            )?;
            let download_relative = download_path
                .strip_prefix(&runner.job.directory)
                .map_err(|_| Error::refuse("unsafe_download_destination"))?;
            if let Some(parent) = download_relative.parent() {
                runner.dir.create_dir(parent)?;
            }
            // The isolated installer resolves it and checks index-supplied hashes.
            if !source && download.bytes.is_none() {
                continue;
            }
            if source {
                self.stage_source(download, plan, runner).await?;
            } else {
                let destination = rebase_path(
                    &download.destination,
                    &plan.destination,
                    &runner.job.directory,
                )?;
                let remaining = remaining_disk(runner).await?;
                tokio::select! {
                    result = self.inputs.artifact(&download.origin, &destination, remaining) => result?,
                    _ = tokio::time::sleep_until(runner.deadline.into()) => return Err(Error::refuse("timeout")),
                    _ = wait_cancel(runner) => return Err(Error::refuse("cancelled")),
                }
            }
            let destination = rebase_path(
                &download.destination,
                &plan.destination,
                &runner.job.directory,
            )?;
            let relative = destination
                .strip_prefix(&runner.job.directory)
                .map_err(|_| Error::refuse("unsafe_download_destination"))?;
            let file = runner.dir.open_file(relative)?;
            let limit = plan.limits.disk;
            let (hash, bytes) = runner
                .blocking(move |control| hash_file(file, limit, &|| control.check()))
                .await?;
            receipt.inputs.push(InputObservation {
                origin: download.origin.clone(),
                identity: download.identity.clone(),
                expected_sha256: download.expected_sha256.clone(),
                observed_sha256: hash.clone(),
                hash_coverage: if download
                    .expected_sha256
                    .as_ref()
                    .is_some_and(|h| h != &hash)
                {
                    "expected hash mismatch"
                } else if download.expected_sha256.is_some() {
                    "expected hash verified"
                } else if source {
                    "Git commit pinned; bundle hash observed, provenance unknown"
                } else {
                    "no hash supplied; observed hash only"
                }
                .into(),
            });
            remaining_disk(runner).await?;
            runner.dir.write(
                Path::new("receipt.incomplete.json"),
                &serde_json::to_vec(&receipt)?,
            )?;
            if download.bytes.is_some_and(|n| n != bytes) {
                return Err(Error::refuse("artifact_size_mismatch"));
            }
            if download
                .expected_sha256
                .as_ref()
                .is_some_and(|h| h != &hash)
            {
                return Err(Error::refuse("artifact SHA-256 mismatch"));
            }
        }
        for patch in &verified.patches {
            spec::verify_artifact(&patch.bytes, Some(&patch.declaration.sha256))?;
            let relative = Path::new("patches").join(&patch.declaration.path);
            if let Some(parent) = relative.parent() {
                runner.dir.create_dir(parent)?;
            }
            runner.dir.write(&relative, &patch.bytes)?;
            receipt.inputs.push(InputObservation {
                origin: patch.declaration.path.clone(),
                identity: "patch".into(),
                expected_sha256: Some(patch.declaration.sha256.clone()),
                observed_sha256: digest(&patch.bytes),
                hash_coverage: "expected hash verified".into(),
            });
        }
        if plan.mode == Mode::Strict {
            let lock = verified
                .lock
                .as_ref()
                .ok_or_else(|| Error::refuse("strict_lock_missing"))?;
            for artifact in lock.artifacts.iter().filter(|a| {
                matches!(
                    a.role,
                    spec::ArtifactRole::Python | spec::ArtifactRole::BuildTool
                )
            }) {
                let download = plan
                    .downloads
                    .iter()
                    .find(|d| d.origin == artifact.url)
                    .ok_or_else(|| Error::refuse("locked_interpreter_missing"))?;
                let relative = download
                    .destination
                    .strip_prefix(&plan.destination)
                    .map_err(|_| Error::refuse("unsafe_locked_path"))?;
                let target = if artifact.role == spec::ArtifactRole::Python {
                    PathBuf::from("interpreter")
                } else {
                    Path::new("tools").join(&artifact.id)
                };
                let relative = relative.to_owned();
                let extraction_target = target.clone();
                let limit = remaining_disk(runner).await?;
                runner
                    .blocking(move |control| {
                        archive::extract(
                            &control.dir,
                            &relative,
                            &extraction_target,
                            limit,
                            &|| control.check(),
                        )
                    })
                    .await?;
                if artifact.role == spec::ArtifactRole::BuildTool {
                    let binary = if artifact.name == "rust" {
                        "rustc"
                    } else {
                        &artifact.name
                    };
                    let executable = artifact
                        .path
                        .as_ref()
                        .map(PathBuf::from)
                        .unwrap_or_else(|| Path::new("bin").join(binary));
                    if executable.file_name().is_none_or(|name| name != binary)
                        || runner
                            .dir
                            .open_file(&target.join(executable))?
                            .metadata()?
                            .mode()
                            & 0o111
                            == 0
                    {
                        return Err(Error::refuse("locked_tool_not_executable"));
                    }
                }
            }
        }
        self.measure_tools(plan, runner, &mut receipt).await?;
        runner.dir.write(
            Path::new("receipt.incomplete.json"),
            &serde_json::to_vec(&receipt)?,
        )?;
        runner.job.state = State::Building;
        persist(runner.dir, runner.job)?;
        if plan.spec.build.backend == Backend::NativeArchive {
            let artifact = if let Some(lock) = &verified.lock {
                let archive = lock
                    .artifacts
                    .iter()
                    .find(|a| a.role == spec::ArtifactRole::Archive)
                    .ok_or_else(|| Error::refuse("locked_archive_missing"))?;
                plan.downloads
                    .iter()
                    .find(|d| d.origin == archive.url)
                    .ok_or_else(|| Error::refuse("locked_archive_missing"))?
                    .destination
                    .strip_prefix(&plan.destination)
                    .map_err(|_| Error::refuse("unsafe_locked_path"))?
                    .to_owned()
            } else {
                PathBuf::from("downloads/archive")
            };
            let limit = remaining_disk(runner).await?;
            runner
                .blocking(move |control| {
                    archive::extract(&control.dir, &artifact, Path::new("prefix"), limit, &|| {
                        control.check()
                    })
                })
                .await?;
        }
        let mut source_inspected = false;
        let mut patch_index = 0;
        let mut patch_budget = PatchBudget::default();
        for invocation in &plan.invocations {
            let mut invocation =
                rebase_invocation(invocation, &plan.destination, &runner.job.directory)?;
            let is_source_command = invocation.argv.first().is_some_and(|p| p == "git");
            let is_patch = invocation.argv.iter().any(|a| a == "apply");
            let is_checkout = is_source_command && invocation.argv.iter().any(|a| a == "checkout");
            if (!is_source_command || is_patch) && !source_inspected && plan.spec.source.is_some() {
                let expected = plan
                    .spec
                    .source
                    .as_ref()
                    .and_then(|source| source.tree_sha256.clone());
                runner
                    .blocking(move |control| inspect_source(control, expected.as_deref()))
                    .await?;
                source_inspected = true;
            }
            if invocation.argv.iter().any(|a| a == "apply") {
                let patch = verified
                    .patches
                    .get(patch_index)
                    .ok_or_else(|| Error::refuse("unverified_patch"))?;
                if patch.bytes.len() as u64 > patch_budget.per_patch.min(patch_budget.remaining) {
                    return Err(Error::refuse("patch_inspection_limit"));
                }
                let patch = patch.clone();
                patch_budget = runner
                    .blocking(move |control| {
                        verify_patch_context(&control.dir, &patch, &mut patch_budget, &|| {
                            control.check()
                        })?;
                        Ok(patch_budget)
                    })
                    .await?;
                patch_index += 1;
            }
            if let Some(index) = invocation
                .argv
                .iter()
                .position(|a| a.starts_with("@built-wheel:"))
            {
                let wheel = validate_wheel(runner.dir, &plan.spec)?;
                invocation.argv[index] = runner
                    .job
                    .directory
                    .join(wheel)
                    .to_string_lossy()
                    .into_owned();
            }
            let invocation = if plan.mode == Mode::Strict {
                inputs::confine(invocation, &runner.job.directory)?
            } else {
                invocation
            };
            let inspecting_wheel = invocation
                .argv
                .iter()
                .any(|argument| argument == spec::WHEEL_METADATA_INSPECTION);
            runner
                .run(
                    if inspecting_wheel {
                        CommandPhase::OutputInspection
                    } else if is_source_command {
                        CommandPhase::SourcePreparation
                    } else {
                        CommandPhase::Build
                    },
                    &invocation.argv,
                    &invocation.cwd,
                    &invocation.env,
                )
                .await
                .map_err(|error| {
                    if inspecting_wheel {
                        Error::refuse("artifact_wheel_identity_mismatch")
                    } else {
                        error
                    }
                })?;
            remaining_disk(runner).await?;
            if is_checkout {
                // A main-tree link must not redirect the next explicit
                // submodule initialization outside the private source tree.
                runner
                    .blocking(|control| {
                        validate_source_links(
                            &control.dir.entries_under_controlled(
                                Path::new("source"),
                                true,
                                false,
                                &|| control.check(),
                            )?,
                            &|| control.check(),
                        )
                    })
                    .await?;
                source_inspected = plan
                    .spec
                    .source
                    .as_ref()
                    .is_some_and(|s| s.tree_sha256.is_none());
            }
        }
        inspect_reports(runner.dir, &mut receipt)?;
        if plan.spec.build.backend == Backend::PythonWheel {
            let python = runner
                .job
                .directory
                .join("venv/bin/python")
                .to_string_lossy()
                .into_owned();
            let argv = vec![
                python,
                "-I".into(),
                "-B".into(),
                "-m".into(),
                "pip".into(),
                "--isolated".into(),
                "check".into(),
            ];
            let cwd = runner.job.directory.clone();
            let inspection = Invocation {
                argv,
                cwd,
                env: receipt.settings.clone(),
            };
            let inspection = if plan.mode == Mode::Strict {
                inputs::confine(inspection, &runner.job.directory)?
            } else {
                inspection
            };
            runner
                .run(
                    CommandPhase::OutputInspection,
                    &inspection.argv,
                    &inspection.cwd,
                    &inspection.env,
                )
                .await?;
        }
        let output = if plan.spec.build.backend == Backend::PythonWheel {
            "venv"
        } else {
            "prefix"
        };
        receipt.manifest = runner
            .blocking(move |control| {
                Ok(control
                    .dir
                    .entries_under_controlled(Path::new(output), false, true, &|| {
                        control.check()
                    })?)
            })
            .await?;
        if !receipt.manifest.iter().any(|entry| entry.sha256.is_some()) {
            return Err(Error::refuse("empty_output_manifest"));
        }
        if plan.spec.build.backend == Backend::PythonWheel {
            inspect_distribution_metadata(runner.dir, &plan.spec, &mut receipt)?;
        }
        receipt.build_log_sha256 = digest(&runner.log);
        receipt.build_log_truncated = log_truncated(&runner.log);
        Ok(receipt)
    }

    async fn stage_source(
        &self,
        download: &spec::Download,
        plan: &InstallPlan,
        runner: &mut process::Runner<'_>,
    ) -> Result<()> {
        let destination = rebase_path(
            &download.destination,
            &plan.destination,
            &runner.job.directory,
        )?;
        let limit = remaining_disk(runner).await?;
        let mirrored = tokio::select! {
            result = self.inputs.source_bundle(&download.origin, &download.identity, &destination, limit) => result?,
            _ = tokio::time::sleep_until(runner.deadline.into()) => return Err(Error::refuse("timeout")),
            _ = wait_cancel(runner) => return Err(Error::refuse("cancelled")),
        };
        if mirrored {
            return Ok(());
        }
        let staging = runner.job.directory.join("fetch-source");
        if staging.exists() {
            runner.dir.remove(Path::new("fetch-source"))?;
        }
        let env = rebase_env(
            source_git_env(plan)?,
            &plan.destination,
            &runner.job.directory,
        );
        let cwd = runner.job.directory.clone();
        runner
            .run(
                CommandPhase::SourcePreparation,
                &git_args([
                    "init".into(),
                    "--bare".into(),
                    staging.to_string_lossy().into_owned(),
                ]),
                &cwd,
                &env,
            )
            .await?;
        let parsed = reqwest::Url::parse(&download.origin)
            .map_err(|_| Error::refuse("invalid_remote_origin"))?;
        let hostname = parsed
            .host_str()
            .ok_or_else(|| Error::refuse("invalid_remote_origin"))?;
        let port = parsed
            .port_or_known_default()
            .ok_or_else(|| Error::refuse("invalid_remote_origin"))?;
        let addresses = tokio::select! {
            result = tokio::net::lookup_host((hostname, port)) => result?,
            _ = tokio::time::sleep_until(runner.deadline.into()) => return Err(Error::refuse("timeout")),
            _ = wait_cancel(runner) => return Err(Error::refuse("cancelled")),
        };
        let addresses: Vec<_> = addresses.map(|address| address.ip()).collect();
        if addresses.is_empty() {
            return Err(Error::refuse("remote_origin_unresolved"));
        }
        for address in &addresses {
            spec::validate_origin_address(&download.origin, *address, &plan.host)
                .map_err(|error| Error::refuse(error.to_string()))?;
        }
        let address = addresses[0];
        let address = if address.is_ipv6() {
            format!("[{address}]")
        } else {
            address.to_string()
        };
        let mut fetch = git_args([
            "fetch".into(),
            "--no-tags".into(),
            "--no-recurse-submodules".into(),
            "--".into(),
            download.origin.clone(),
            download.identity.clone(),
        ]);
        // ADR 0044 §2: pin the address checked above; do not resolve again in Git.
        fetch.splice(
            1..1,
            [
                "-c".into(),
                format!("http.curloptResolve={hostname}:{port}:{address}"),
            ],
        );
        runner
            .run(CommandPhase::SourcePreparation, &fetch, &staging, &env)
            .await?;
        runner
            .run(
                CommandPhase::SourcePreparation,
                &git_args([
                    "update-ref".into(),
                    "refs/heads/selected".into(),
                    download.identity.clone(),
                ]),
                &staging,
                &env,
            )
            .await?;
        runner
            .run(
                CommandPhase::SourcePreparation,
                &git_args([
                    "bundle".into(),
                    "create".into(),
                    destination.to_string_lossy().into_owned(),
                    "refs/heads/selected".into(),
                ]),
                &staging,
                &env,
            )
            .await?;
        runner.dir.remove(Path::new("fetch-source"))?;
        Ok(())
    }
    async fn measure_tools(
        &self,
        plan: &InstallPlan,
        runner: &mut process::Runner<'_>,
        receipt: &mut Receipt,
    ) -> Result<()> {
        receipt.toolchain.insert(
            "platform".into(),
            format!("{} {}", plan.host.platform.os, plan.host.platform.arch),
        );
        if let Some(python) = &plan.spec.python {
            let executable = if plan.mode == Mode::Strict {
                runner.job.directory.join("interpreter/bin/python")
            } else {
                plan.host
                    .python
                    .as_ref()
                    .ok_or_else(|| Error::refuse("interpreter_unavailable"))?
                    .executable
                    .clone()
            };
            let invocation = Invocation {
                argv: vec![
                    executable.to_string_lossy().into_owned(),
                    "-I".into(),
                    "-S".into(),
                    "-B".into(),
                    "-c".into(),
                    "import sys; print('.'.join(map(str,sys.version_info[:3])))".into(),
                ],
                cwd: runner.job.directory.clone(),
                env: receipt.settings.clone(),
            };
            let invocation = if plan.mode == Mode::Strict {
                inputs::confine(invocation, &runner.job.directory)?
            } else {
                invocation
            };
            runner
                .run(
                    CommandPhase::PrerequisiteCheck,
                    &invocation.argv,
                    &invocation.cwd,
                    &invocation.env,
                )
                .await?;
            let observed = String::from_utf8_lossy(&runner.last_output)
                .trim()
                .to_owned();
            if observed != python.version {
                return Err(Error::refuse("interpreter_version_mismatch"));
            }
            receipt.toolchain.insert("python".into(), observed);
            runner.dir.write(
                Path::new("receipt.incomplete.json"),
                &serde_json::to_vec(receipt)?,
            )?;
        }
        receipt.toolchain.insert(
            "kernel".into(),
            std::fs::read_to_string("/proc/sys/kernel/osrelease")?
                .trim()
                .into(),
        );
        for tool in plan
            .spec
            .build
            .tools
            .iter()
            .chain(plan.spec.prerequisites.compiler.iter())
        {
            let name = serde_json::to_value(tool.name)?
                .as_str()
                .ok_or_else(|| Error::refuse("invalid_tool"))?
                .to_owned();
            let program = if name == "rust" { "rustc" } else { &name };
            let cwd = runner.job.directory.clone();
            let invocation = Invocation {
                argv: vec![program.into(), "--version".into()],
                cwd,
                env: receipt.settings.clone(),
            };
            let invocation = if plan.mode == Mode::Strict {
                inputs::confine(invocation, &runner.job.directory)?
            } else {
                invocation
            };
            runner
                .run(
                    CommandPhase::PrerequisiteCheck,
                    &invocation.argv,
                    &invocation.cwd,
                    &invocation.env,
                )
                .await?;
            let observed = String::from_utf8_lossy(&runner.last_output)
                .trim()
                .to_owned();
            if !observed
                .split(|c: char| !(c.is_ascii_alphanumeric() || c == '.' || c == '+' || c == '-'))
                .any(|word| word == tool.version)
            {
                return Err(Error::refuse(format!(
                    "prerequisite_version_mismatch: {name}"
                )));
            }
            receipt.toolchain.insert(name, observed);
            runner.dir.write(
                Path::new("receipt.incomplete.json"),
                &serde_json::to_vec(receipt)?,
            )?;
        }
        if let Some(version) = &plan.spec.prerequisites.cuda_toolkit {
            let cwd = runner.job.directory.clone();
            let invocation = Invocation {
                argv: vec!["nvcc".into(), "--version".into()],
                cwd,
                env: receipt.settings.clone(),
            };
            let invocation = if plan.mode == Mode::Strict {
                inputs::confine(invocation, &runner.job.directory)?
            } else {
                invocation
            };
            runner
                .run(
                    CommandPhase::PrerequisiteCheck,
                    &invocation.argv,
                    &invocation.cwd,
                    &invocation.env,
                )
                .await?;
            let observed = String::from_utf8_lossy(&runner.last_output)
                .trim()
                .to_owned();
            if !observed.contains(&format!("release {version},")) {
                return Err(Error::refuse("cuda_toolkit_prerequisite_mismatch"));
            }
            receipt.toolchain.insert("cuda_toolkit".into(), observed);
            runner.dir.write(
                Path::new("receipt.incomplete.json"),
                &serde_json::to_vec(receipt)?,
            )?;
        }
        Ok(())
    }

    pub fn inspect(&self, operation: &str) -> Result<Job> {
        token(operation)?;
        let dir = match safe_fs::Directory::open(&job_directory(&self.host, operation)) {
            Ok(dir) => dir,
            Err(error) => return self.uncertain_directory(operation, error.into()),
        };
        self.inspect_with(&dir, operation, read_complete)
            .map(|(job, _)| job)
    }

    fn inspect_with<T>(
        &self,
        dir: &safe_fs::Directory,
        operation: &str,
        complete: impl FnOnce(&safe_fs::Directory, &Job) -> Result<T>,
    ) -> Result<(Job, Option<T>)> {
        let mut job = match read_job(dir) {
            Ok(job) => job,
            Err(error) => {
                return self
                    .uncertain_directory(operation, error)
                    .map(|job| (job, None))
            }
        };
        if let Err(error) = validate_job(&job_directory(&self.host, operation), operation, &job) {
            return self
                .uncertain_directory(operation, error)
                .map(|job| (job, None));
        }
        if job.state == State::Installed {
            if let Ok(receipt) = complete(dir, &job) {
                return Ok((job, Some(receipt)));
            }
            job.state = State::OutcomeUnknown;
            job.charged = true;
            job.error = Some("invalid_install_receipt".into());
        }
        Ok((job, None))
    }
    fn uncertain_directory(&self, operation: &str, error: Error) -> Result<Job> {
        let directory = job_directory(&self.host, operation);
        let metadata = match std::fs::symlink_metadata(&directory) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Err(Error::refuse("operation_not_found"));
            }
            result => result?,
        };
        if !metadata.is_dir() {
            return Err(error);
        }
        // ADR 0044 §4: synthetic evidence is never persisted, adopted or cleaned.
        // No memory reservation can be inferred without a valid journal.
        Ok(Job {
            schema_version: 1,
            operation_id: operation.into(),
            spec_digest: String::new(),
            plan_digest: String::new(),
            directory,
            home: self.host.home.clone(),
            state: State::OutcomeUnknown,
            limits: self.host.policy.clone(),
            charged: true,
            disk_bytes: metadata.blocks().saturating_mul(512),
            error: Some("installation_record_unknown".into()),
            process: None,
            owner: process::Identity::read(std::process::id())?,
            spawn_pending: true,
            scope: None,
            command: None,
        })
    }
    /// A restart never replays a build. Missing ownership evidence retains charges.
    pub fn reconcile(&self, operation: &str) -> Result<Job> {
        token(operation)?;
        let inspected = self.inspect(operation)?;
        if inspected.error.as_deref() == Some("installation_record_unknown") {
            return Ok(inspected);
        }
        let dir = safe_fs::Directory::open(&self.host.install_root.join(operation))?;
        let Some(_lock) = Lock::acquire(&dir, Path::new(".lock"), true)? else {
            return self.inspect(operation);
        };
        let mut job = read_job(&dir)?;
        validate_job(&job_directory(&self.host, operation), operation, &job)?;
        let boot = std::fs::read_to_string("/proc/sys/kernel/random/boot_id")?;
        let owner_exited = job.owner.boot == boot.trim() && job.owner.exited();
        let mut scope_exit_verified = false;
        // ADR 0044 §4: a crash can leave an empty scope even after the
        // terminal journal. Ownership checks precede every removal attempt.
        if owner_exited {
            if let Some(scope) = job
                .scope
                .as_ref()
                .and_then(|scope| scope.owned(operation).ok())
            {
                if matches!(scope.populated(), Ok(false)) {
                    scope_exit_verified = true;
                    if scope.remove_empty().is_ok() {
                        job.scope = None;
                        persist(&dir, &job)?;
                    }
                }
            }
        }
        if process::terminal(job.state) {
            return self.inspect(operation);
        }
        // SPEC §4.2 / ADR 0044 §4: publication failure must not adopt the
        // receipt as success, but still reconcile owned exit and release
        // proven-ended work. Provenance uncertainty is not permanent ownership.
        let completion_unavailable = job.error.as_deref() == Some("completion_record_unavailable");
        if !completion_unavailable && dir.open_file(Path::new("receipt.complete.json")).is_ok() {
            read_complete(&dir, &job)?;
            job.state = State::Installed;
            job.charged = false;
            job.process = None;
            persist(&dir, &job)?;
            return Ok(job);
        }
        // SPEC §4.2 / ADR 0044 §4: a same-boot, descriptor-verified owned
        // scope also proves ownership of descendants after their leader exits.
        if owner_exited {
            if let Some(identity) = &job.scope {
                if let Ok(scope) = identity.owned(operation) {
                    if matches!(scope.populated(), Ok(true)) {
                        scope.kill()?;
                        let deadline = Instant::now() + Duration::from_secs(2);
                        while scope.populated().unwrap_or(true) && Instant::now() < deadline {
                            std::thread::sleep(Duration::from_millis(25));
                        }
                    }
                    if matches!(scope.populated(), Ok(false)) {
                        scope_exit_verified = true;
                        if scope.remove_empty().is_ok() {
                            job.scope = None;
                        }
                    }
                }
            } else if let Some(identity) = &job.process {
                // ADR 0044 §4, issue #417: no matching live leader means no
                // signal. Always inspect the remaining group below, including
                // after a raced ESRCH.
                if process::kill_owned_group(identity).unwrap_or(false) {
                    let deadline = Instant::now() + Duration::from_secs(2);
                    while matches!(process::group_present(identity.pid), Ok(true))
                        && Instant::now() < deadline
                    {
                        std::thread::sleep(Duration::from_millis(25));
                    }
                }
            }
        }
        let absent = if job.owner.boot != boot.trim() || scope_exit_verified {
            true
        } else if let Some(scope) = &job.scope {
            // A vanished or replaced scope is not evidence of process exit.
            !scope.populated(operation).unwrap_or(true)
        } else if job.spawn_pending {
            false
        } else if let Some(identity) = &job.process {
            !tracked_process_present(identity)
        } else {
            true
        };
        if absent {
            job.state = State::Failed;
            if !completion_unavailable {
                job.error = Some("worker_exit_reconciled".into());
            }
            job.charged = false;
            job.process = None;
            finish_interrupted_receipt(&dir, &job)?;
            cleanup(&dir)?;
        } else {
            job.state = State::OutcomeUnknown;
            job.charged = true;
            if !completion_unavailable {
                job.error = Some("worker_ownership_unknown".into());
            }
            if dir.open_file(Path::new("plan.json")).is_ok() {
                finish_interrupted_receipt(&dir, &job)?;
            }
        }
        persist(&dir, &job)?;
        Ok(job)
    }
    /// Durable cancellation is observed by the owner before it cleans output.
    pub async fn cancel(&self, operation: &str) -> Result<Job> {
        token(operation)?;
        let directory = job_directory(&self.host, operation);
        let dir =
            safe_fs::Directory::open(&directory).map_err(Error::missing("operation_not_found"))?;
        let job = self.inspect(operation)?;
        if process::terminal(job.state) {
            return Ok(job);
        }
        dir.write(Path::new("cancel.request"), b"cancel")?;
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            if let Some(lock) = Lock::acquire(&dir, Path::new(".lock"), true)? {
                let mut job = read_job(&dir)?;
                validate_job(&directory, operation, &job)?;
                if dir.open_file(Path::new("receipt.complete.json")).is_ok() {
                    drop(lock);
                    return self.reconcile(operation);
                }
                if let Some(scope) = job
                    .scope
                    .as_ref()
                    .and_then(|scope| scope.owned(operation).ok())
                {
                    let boot = std::fs::read_to_string("/proc/sys/kernel/random/boot_id")?;
                    if job.owner.boot == boot.trim()
                        && job.owner.exited()
                        && scope.populated().is_ok()
                    {
                        if scope.populated()? {
                            scope.kill()?;
                        }
                        let deadline = Instant::now() + Duration::from_secs(2);
                        while scope.populated().unwrap_or(true) {
                            if Instant::now() >= deadline {
                                job.state = State::OutcomeUnknown;
                                job.charged = true;
                                job.error = Some("cancellation_exit_unverified".into());
                                persist(&dir, &job)?;
                                return Ok(job);
                            }
                            tokio::time::sleep(Duration::from_millis(25)).await;
                        }
                        if scope.remove_empty().is_ok() {
                            job.scope = None;
                        }
                        job.state = State::Cancelled;
                        job.charged = false;
                        job.process = None;
                        job.spawn_pending = false;
                        job.error = Some("cancelled".into());
                        finish_interrupted_receipt(&dir, &job)?;
                        cleanup(&dir)?;
                        persist(&dir, &job)?;
                        return Ok(job);
                    }
                }
                drop(lock);
                return self.reconcile(operation);
            }
            if Instant::now() >= deadline {
                let mut observed = self.inspect(operation)?;
                observed.error = Some("cancellation_pending_owner".into());
                return Ok(observed);
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }
    pub fn receipt(&self, operation: &str) -> Result<Receipt> {
        token(operation)?;
        let directory = job_directory(&self.host, operation);
        let dir =
            safe_fs::Directory::open(&directory).map_err(Error::missing("operation_not_found"))?;
        let job = read_job(&dir)?;
        validate_job(&directory, operation, &job)?;
        if job.state != State::Installed {
            return Err(Error::refuse("installation_incomplete"));
        }
        read_complete(&dir, &job)
    }
    pub fn uninstall_preview(&self, operation: &str, usage: &Usage) -> Result<UninstallPlan> {
        self.preview_removal(operation, usage, None)
    }

    fn preview_removal(
        &self,
        operation: &str,
        usage: &Usage,
        resume: Option<&RemovalOwner>,
    ) -> Result<UninstallPlan> {
        token(operation)?;
        let root = self.removal_root(resume)?;
        let dir = root
            .open_directory(Path::new(operation))
            .map_err(Error::missing("operation_not_found"))?;
        self.uninstall_plan(operation, (&root, &dir), usage, resume, None)
    }

    fn removal_root(&self, resume: Option<&RemovalOwner>) -> Result<safe_fs::Directory> {
        safe_fs::Directory::open(&self.host.install_root).map_err(Error::missing(
            if resume.is_some() {
                "uninstall_root_changed"
            } else {
                "operation_not_found"
            },
        ))
    }

    fn uninstall_plan(
        &self,
        operation: &str,
        directories: (&safe_fs::Directory, &safe_fs::Directory),
        usage: &Usage,
        resume: Option<&RemovalOwner>,
        confirmed: Option<&str>,
    ) -> Result<UninstallPlan> {
        usage.refuse_if_used()?;
        let (parent, dir) = directories;
        let parent_id = parent.identity()?;
        let root_id = dir.identity()?;
        if parent_id.device != root_id.device {
            return Err(Error::refuse(safe_fs::MountBoundary.to_string()));
        }
        let (owner, manifest) = if let Some(owner) = resume {
            // Only a verified deletion can checkpoint this identity outside
            // the tree. The job, receipt and lock inside it may already be gone.
            if !owner.root.matches(root_id) || !owner.parent.matches(parent_id) {
                return Err(Error::refuse("uninstall_root_changed"));
            }
            (owner.clone(), None)
        } else {
            let (job, recorded) = self.inspect_with(dir, operation, |dir, job| {
                let bytes = dir.read(Path::new("receipt.complete.json"), MAX_RECEIPT)?;
                let receipt = validate_complete(serde_json::from_slice(&bytes)?, job)?;
                Ok((digest(&bytes), receipt.manifest))
            })?;
            match job.error.as_deref() {
                Some("installation_record_unknown") => {
                    return Err(Error::refuse("uninstall_preflight_failed"))
                }
                Some("invalid_install_receipt") => {
                    return Err(Error::refuse("invalid_install_receipt"))
                }
                _ => {}
            }
            if job.charged
                || !process::terminal(job.state)
                || job.process.as_ref().is_some_and(tracked_process_present)
            {
                return Err(Error::refuse("installation_in_use"));
            }
            let (receipt_sha256, manifest) = recorded.unzip();
            (
                RemovalOwner {
                    root: root_id,
                    parent: parent_id,
                    plan_digest: job.plan_digest,
                    receipt_sha256,
                    recorded: manifest.as_ref().map_or(0, Vec::len),
                },
                manifest,
            )
        };
        // SPEC §15.3 / ADR 0044 §5: consent describes paths, sizes and
        // symlink targets, not file contents. Never re-hash multi-GB engines.
        let files = dir.metadata_entries(owner.recorded).map_err(|e| {
            if is_traversal_limit(&e) {
                Error::refuse(format!("uninstall_inventory_limit: {e}"))
            } else if e
                .get_ref()
                .is_some_and(|e| e.is::<safe_fs::MountBoundary>())
            {
                Error::refuse(e.to_string())
            } else {
                Error::missing("confirmation_stale")(e)
            }
        })?;
        let inventory_sha256 = manifest_digest(&files, &|| Ok(()))?;
        let bound = digest(&serde_json::to_vec(&(
            "keystone.engine-uninstall.v3",
            operation,
            &owner,
            &inventory_sha256,
        ))?);
        if confirmed.is_some_and(|digest| digest != bound) {
            return Err(Error::refuse("confirmation_stale"));
        }
        if let Some(mut manifest) = manifest {
            manifest.sort_unstable_by(|a, b| a.path.cmp(&b.path));
            let mut actual = files.iter().peekable();
            for entry in &manifest {
                // Both inventories are ordered. Consuming a match rejects
                // duplicate receipt paths without a second million-entry index.
                while actual.peek().is_some_and(|a| a.path < entry.path) {
                    actual.next();
                }
                let path = Path::new(&entry.path);
                if !path
                    .components()
                    .all(|part| matches!(part, std::path::Component::Normal(_)))
                    || !(path.starts_with("venv") || path.starts_with("prefix"))
                    || !actual.next().is_some_and(|observed| {
                        !observed.path.ends_with('/')
                            && observed.path == entry.path
                            && observed.bytes == entry.bytes
                            && observed.symlink == entry.symlink
                    })
                {
                    return Err(Error::refuse("invalid_complete_receipt"));
                }
            }
        }
        Ok(UninstallPlan {
            files,
            owner,
            inventory_sha256,
            digest: bound,
        })
    }
    pub fn uninstall(&self, operation: &str, confirmed: &str, usage: &Usage) -> Result<()> {
        self.remove_confirmed(operation, confirmed, usage, None, |_, _| Ok(()))
    }

    fn remove_confirmed(
        &self,
        operation: &str,
        confirmed: &str,
        usage: &Usage,
        resume: Option<&RemovalOwner>,
        begin: impl FnOnce(&RemovalOwner, &safe_fs::Directory) -> Result<()>,
    ) -> Result<()> {
        token(operation)?;
        let root = self.removal_root(resume)?;
        let _root_lock = Lock::acquire(&root, Path::new(".lock"), true)
            .map_err(Error::uninstall_preflight)?
            .ok_or_else(|| Error::refuse("install_root_busy"))?;
        let dir = root
            .open_directory(Path::new(operation))
            .map_err(Error::missing("operation_not_found"))?;
        let _lock = if resume.is_none() {
            Some(
                Lock::acquire(&dir, Path::new(".lock"), true)
                    .map_err(Error::uninstall_preflight)?
                    .ok_or_else(|| Error::refuse("operation_busy"))?,
            )
        } else {
            None
        };
        let plan = self
            .uninstall_plan(operation, (&root, &dir), usage, resume, Some(confirmed))
            .map_err(Error::uninstall_preflight)?;
        begin(&plan.owner, &root)?;
        drop(plan);
        root.remove_installation(Path::new(operation), &dir)
            .map_err(|e| {
                if is_traversal_limit(&e) {
                    Error::RemovalLimit(e)
                } else if e
                    .get_ref()
                    .is_some_and(|e| e.is::<safe_fs::MountBoundary>())
                {
                    Error::RemovalMount(e)
                } else {
                    Error::RemovalInterrupted(e)
                }
            })?;
        Ok(())
    }
}

/// Authoritative host usage must include retired profiles and retained bindings.
/// S4 wires this leaf worker to the management ledger; callers may not infer use
/// from the installation's registration status alone (SPEC §4.2 / ADR 0018).
#[derive(Clone, Default)]
pub struct Usage {
    pub registered_profiles: Vec<String>,
    pub running_or_uncertain_processes: Vec<String>,
    pub retained_deployment_bindings: Vec<String>,
}
#[derive(Debug)]
pub struct UninstallPlan {
    files: Vec<ManifestEntry>,
    owner: RemovalOwner,
    inventory_sha256: String,
    pub digest: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct RemovalOwner {
    root: safe_fs::DirectoryId,
    parent: safe_fs::DirectoryId,
    plan_digest: String,
    receipt_sha256: Option<String>,
    recorded: usize,
}
fn is_traversal_limit(error: &std::io::Error) -> bool {
    error
        .get_ref()
        .is_some_and(|e| e.is::<safe_fs::TraversalLimit>())
}

impl Usage {
    fn refuse_if_used(&self) -> Result<()> {
        if !self.registered_profiles.is_empty()
            || !self.running_or_uncertain_processes.is_empty()
            || !self.retained_deployment_bindings.is_empty()
        {
            return Err(Error::refuse("installation_in_use"));
        }
        Ok(())
    }
}

fn tracked_process_present(identity: &process::Identity) -> bool {
    !identity.exited() || process::group_present(identity.pid).unwrap_or(true)
}
fn token(id: &str) -> Result<()> {
    if id.is_empty()
        || id.len() > 128
        || !id
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_')
    {
        Err(Error::refuse("invalid_operation_id"))
    } else {
        Ok(())
    }
}
fn root(host: &HostFacts) -> Result<safe_fs::Directory> {
    if !host.install_root.starts_with(&host.home) || host.install_root == host.home {
        return Err(Error::refuse("install_root_unavailable"));
    }
    let dir = if host.install_root.exists() {
        safe_fs::Directory::open(&host.install_root)?
    } else {
        safe_fs::Directory::create_all(&host.install_root)?
    };
    if dir.open_file(Path::new(".lock")).is_err() {
        match dir.create_new_file(Path::new(".lock")) {
            Ok(file) => file.sync_all()?,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(dir)
}
// Leases retain the explicit-unlock guard, not just its descriptor: an unrelated
// fork must not keep a finished operation's flock until the child executes.
struct Lock(Arc<nix::fcntl::Flock<File>>);
impl Lock {
    fn acquire(dir: &safe_fs::Directory, name: &Path, nonblocking: bool) -> Result<Option<Self>> {
        let file = dir.open_file(name)?;
        let operation = if nonblocking {
            nix::fcntl::FlockArg::LockExclusiveNonblock
        } else {
            nix::fcntl::FlockArg::LockExclusive
        };
        match nix::fcntl::Flock::lock(file, operation) {
            Ok(lock) => Ok(Some(Self(Arc::new(lock)))),
            Err((_, error)) if error == nix::errno::Errno::EWOULDBLOCK => Ok(None),
            Err((_, error)) => Err(std::io::Error::from_raw_os_error(error as i32).into()),
        }
    }
}
fn persist(dir: &safe_fs::Directory, job: &Job) -> Result<()> {
    dir.write(Path::new("job.json"), &serde_json::to_vec(job)?)?;
    Ok(())
}
fn read_job(dir: &safe_fs::Directory) -> Result<Job> {
    let job: Job = serde_json::from_slice(
        &dir.read(Path::new("job.json"), 1 << 20)
            .map_err(Error::missing("outcome_unknown"))?,
    )?;
    if job.schema_version != 1 {
        return Err(Error::refuse("invalid_job_record"));
    }
    Ok(job)
}
fn cleanup(dir: &safe_fs::Directory) -> Result<()> {
    for name in [
        "venv",
        "prefix",
        "build",
        "source",
        "fetch-source",
        "wheels",
        "tmp",
        "cache",
        "home",
        "downloads",
        "interpreter",
        "tools",
        "patches",
        "reports",
    ] {
        match dir.remove(Path::new(name)) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}
fn rebase_path(path: &Path, old: &Path, new: &Path) -> Result<PathBuf> {
    Ok(new.join(
        path.strip_prefix(old)
            .map_err(|_| Error::refuse("plan_path_outside_receipt"))?,
    ))
}
fn rebase_env(env: &BTreeMap<String, String>, old: &Path, new: &Path) -> BTreeMap<String, String> {
    env.iter()
        .map(|(k, v)| {
            (
                k.clone(),
                v.replace(
                    old.to_string_lossy().as_ref(),
                    new.to_string_lossy().as_ref(),
                ),
            )
        })
        .collect()
}
fn rebase_invocation(i: &Invocation, old: &Path, new: &Path) -> Result<Invocation> {
    Ok(Invocation {
        argv: i
            .argv
            .iter()
            .map(|a| {
                a.replace(
                    old.to_string_lossy().as_ref(),
                    new.to_string_lossy().as_ref(),
                )
            })
            .collect(),
        cwd: rebase_path(&i.cwd, old, new)?,
        env: rebase_env(&i.env, old, new),
    })
}
async fn remaining_disk(runner: &process::Runner<'_>) -> Result<u64> {
    let bytes = runner
        .blocking(|control| Ok(control.dir.disk_bytes_controlled(&|| control.check())?))
        .await?;
    runner
        .job
        .limits
        .disk
        .checked_sub(bytes)
        .ok_or_else(|| Error::refuse("disk_limit"))
}
fn hash_file(
    mut file: File,
    limit: u64,
    check: &dyn Fn() -> std::io::Result<()>,
) -> Result<(String, u64)> {
    let mut hash = Sha256::new();
    let mut bytes = 0u64;
    let mut buffer = [0; 65536];
    loop {
        check()?;
        let n = file.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        bytes = bytes
            .checked_add(n as u64)
            .filter(|&n| n <= limit)
            .ok_or_else(|| Error::refuse("disk_limit"))?;
        hash.update(&buffer[..n]);
    }
    Ok((hex::encode(hash.finalize()), bytes))
}
fn inspect_source(control: &safe_fs::Control, expected: Option<&str>) -> Result<()> {
    let files = control.dir.entries_under_controlled(
        Path::new("source"),
        true,
        expected.is_some(),
        &|| control.check(),
    )?;
    validate_source_links(&files, &|| control.check())?;
    if let Some(expected) = expected {
        let bytes = serde_json::to_vec(&files)?;
        let mut hash = Sha256::new();
        for chunk in bytes.chunks(64 * 1024) {
            control.check()?;
            hash.update(chunk);
        }
        if hex::encode(hash.finalize()) != expected {
            return Err(Error::refuse("source_tree_hash_mismatch"));
        }
    }
    Ok(())
}

// SPEC §15.3 / ADR 0044: resolve only pinned link text, never host paths.
// Internal and generated-tree links are valid; escapes and cycles are not.
fn validate_source_links(
    files: &[ManifestEntry],
    check: &dyn Fn() -> std::io::Result<()>,
) -> Result<()> {
    let mut links = BTreeMap::new();
    for entry in files {
        check()?;
        if let (Some(path), Some(target)) =
            (entry.path.strip_prefix("source/"), entry.symlink.as_deref())
        {
            links.insert(path, target);
        }
    }
    for (path, target) in &links {
        check()?;
        if target.starts_with('/') {
            return Err(Error::refuse("source_symlink_escape"));
        }
        let mut resolved = Path::new(path).parent().unwrap_or(Path::new("")).to_owned();
        let mut pending: std::collections::VecDeque<_> = target.split('/').collect();
        let mut followed = 0usize;
        while let Some(part) = pending.pop_front() {
            check()?;
            match part {
                "" | "." => {}
                ".." => {
                    if !resolved.pop() {
                        return Err(Error::refuse("source_symlink_escape"));
                    }
                }
                name => {
                    resolved.push(name);
                    if let Some(target) = links.get(
                        resolved
                            .to_str()
                            .ok_or_else(|| Error::refuse("source_path_encoding"))?,
                    ) {
                        followed += 1;
                        if followed > 64 {
                            return Err(Error::refuse("source_symlink_cycle"));
                        }
                        if target.starts_with('/') {
                            return Err(Error::refuse("source_symlink_escape"));
                        }
                        resolved.pop();
                        for part in target.rsplit('/') {
                            pending.push_front(part);
                        }
                    }
                }
            }
        }
    }
    Ok(())
}
fn inspect_reports(dir: &safe_fs::Directory, receipt: &mut Receipt) -> Result<()> {
    let mut reports = Vec::new();
    for entry in dir.entries_under(Path::new("reports"), false, false)? {
        if !entry.path.ends_with(".json") {
            continue;
        }
        let counter = Path::new(&entry.path)
            .file_stem()
            .and_then(|s| s.to_str())
            .and_then(|s| s.parse::<u64>().ok())
            .ok_or_else(|| Error::refuse("invalid_installer_report_name"))?;
        reports.push((counter, entry));
    }
    reports.sort_unstable_by_key(|(counter, _)| *counter);
    for (_, entry) in reports {
        let value: serde_json::Value =
            serde_json::from_slice(&dir.read(Path::new(&entry.path), 16 << 20)?)?;
        for installed in value["install"]
            .as_array()
            .ok_or_else(|| Error::refuse("invalid_installer_report"))?
        {
            let name = installed["metadata"]["name"]
                .as_str()
                .ok_or_else(|| Error::refuse("invalid_installer_report"))?
                .to_owned();
            let version = installed["metadata"]["version"]
                .as_str()
                .ok_or_else(|| Error::refuse("invalid_installer_report"))?
                .to_owned();
            let origin = installed["download_info"]["url"]
                .as_str()
                .map(str::to_owned);
            let hash = installed["download_info"]["archive_info"]["hashes"]["sha256"]
                .as_str()
                .map(str::to_owned);
            if let Some(origin) = &origin {
                let observed = hash.clone().unwrap_or_default();
                if !receipt
                    .inputs
                    .iter()
                    .any(|i| i.origin == *origin && i.observed_sha256 == observed)
                {
                    // ADR 0044 §4: pip's report hashes downloaded bytes too. Only
                    // a link fragment is independently attributable to the index.
                    let supplied = origin
                        .split_once('#')
                        .and_then(|(_, fragment)| {
                            fragment
                                .split('&')
                                .find_map(|field| field.strip_prefix("sha256="))
                        })
                        .filter(|value| {
                            value.len() == 64 && value.bytes().all(|b| b.is_ascii_hexdigit())
                        })
                        .map(|value| value.to_ascii_lowercase());
                    let coverage = if hash.is_none() {
                        "provenance unknown; observed hash unavailable"
                    } else if supplied.is_some() {
                        "index-supplied hash and observed hash recorded"
                    } else {
                        "provenance unknown; installer report does not identify whether the index supplied a hash"
                    };
                    receipt.inputs.push(InputObservation {
                        origin: origin.clone(),
                        identity: format!("{name}=={version}"),
                        expected_sha256: supplied,
                        observed_sha256: observed,
                        hash_coverage: coverage.into(),
                    });
                }
            }
            receipt
                .installed_packages
                .retain(|p| !p.name.eq_ignore_ascii_case(&name));
            receipt.installed_packages.push(InstalledPackage {
                name,
                version,
                origin,
                sha256: hash,
            });
        }
    }
    Ok(())
}

// SPEC §15.3 / ADR 0044 §2: repeated headers must not multiply target reads
// without bound. These include patch input and every target byte inspected.
const PATCH_INSPECT_BYTES: u64 = 8 << 20;
const JOB_PATCH_INSPECT_BYTES: u64 = 64 << 20;
struct PatchBudget {
    remaining: u64,
    per_patch: u64,
}
impl Default for PatchBudget {
    fn default() -> Self {
        Self {
            remaining: JOB_PATCH_INSPECT_BYTES,
            per_patch: PATCH_INSPECT_BYTES,
        }
    }
}
impl PatchBudget {
    fn charge(&mut self, patch_remaining: &mut u64, bytes: u64) -> Result<()> {
        if bytes > *patch_remaining || bytes > self.remaining {
            return Err(Error::refuse("patch_inspection_limit"));
        }
        *patch_remaining -= bytes;
        self.remaining -= bytes;
        Ok(())
    }
}

/// Git rejects fuzz but permits offsets; require the declared hunk positions.
fn verify_patch_context(
    dir: &safe_fs::Directory,
    patch: &spec::VerifiedPatch,
    budget: &mut PatchBudget,
    check: &dyn Fn() -> std::io::Result<()>,
) -> Result<()> {
    check()?;
    let mut patch_remaining = budget.per_patch;
    budget.charge(&mut patch_remaining, patch.bytes.len() as u64)?;
    let text = std::str::from_utf8(&patch.bytes).map_err(|_| Error::refuse("binary_patch"))?;
    let mut original = String::new();
    let mut offsets = Vec::new();
    let mut position = 0usize;
    let (mut old_remaining, mut new_remaining) = (0usize, 0usize);
    for line in text.split_terminator('\n') {
        check()?;
        if old_remaining != 0 || new_remaining != 0 {
            match line.as_bytes().first() {
                Some(b' ' | b'-') => {
                    let start = offsets
                        .get(position)
                        .copied()
                        .ok_or_else(|| Error::refuse("patch_context_mismatch"))?;
                    let end = offsets
                        .get(position + 1)
                        .map(|&n| n - 1)
                        .unwrap_or_else(|| original.len() - usize::from(original.ends_with('\n')));
                    if original.get(start..end) != Some(&line[1..]) {
                        return Err(Error::refuse("patch_context_mismatch"));
                    }
                    position += 1;
                    old_remaining = old_remaining
                        .checked_sub(1)
                        .ok_or_else(|| Error::refuse("invalid_patch"))?;
                    if line.starts_with(' ') {
                        new_remaining = new_remaining
                            .checked_sub(1)
                            .ok_or_else(|| Error::refuse("invalid_patch"))?;
                    }
                }
                Some(b'+') => {
                    new_remaining = new_remaining
                        .checked_sub(1)
                        .ok_or_else(|| Error::refuse("invalid_patch"))?
                }
                Some(b'\\') => {}
                _ => return Err(Error::refuse("invalid_patch")),
            }
        } else if let Some(path) = line.strip_prefix("--- ") {
            let path = path
                .split_whitespace()
                .next()
                .ok_or_else(|| Error::refuse("invalid_patch"))?;
            offsets.clear();
            if path == "/dev/null" {
                original.clear();
            } else {
                let path = path
                    .split('/')
                    .skip(usize::from(patch.declaration.strip))
                    .collect::<Vec<_>>()
                    .join("/");
                let path = Path::new("source").join(path);
                let length = dir.open_file(&path)?.metadata()?.len();
                budget.charge(&mut patch_remaining, length)?;
                original = String::from_utf8(dir.read_controlled(&path, length, check)?)
                    .map_err(|_| Error::refuse("binary_patch"))?;
                if !original.is_empty() {
                    offsets.push(0);
                }
                for (index, byte) in original.bytes().enumerate() {
                    if index % (64 * 1024) == 0 {
                        check()?;
                    }
                    if byte == b'\n' && index + 1 < original.len() {
                        offsets.push(index + 1);
                    }
                }
            }
        } else if line.starts_with("@@ ") {
            let mut fields = line.split_whitespace().skip(1);
            let old = fields
                .next()
                .and_then(|s| s.strip_prefix('-'))
                .ok_or_else(|| Error::refuse("invalid_patch"))?;
            let new = fields
                .next()
                .and_then(|s| s.strip_prefix('+'))
                .ok_or_else(|| Error::refuse("invalid_patch"))?;
            let range = |value: &str| -> Result<(usize, usize)> {
                let (start, count) = value.split_once(',').unwrap_or((value, "1"));
                Ok((
                    start.parse().map_err(|_| Error::refuse("invalid_patch"))?,
                    count.parse().map_err(|_| Error::refuse("invalid_patch"))?,
                ))
            };
            let (start, count) = range(old)?;
            position = start.saturating_sub(1);
            old_remaining = count;
            new_remaining = range(new)?.1;
        }
    }
    if old_remaining != 0 || new_remaining != 0 {
        return Err(Error::refuse("invalid_patch"));
    }
    Ok(())
}

fn git_args<const N: usize>(args: [String; N]) -> Vec<String> {
    let mut argv = spec::secure_git_argv();
    argv.extend(args);
    argv
}

fn job_directory(host: &HostFacts, operation: &str) -> PathBuf {
    host.install_root.join(operation)
}
fn validate_job(directory: &Path, operation: &str, job: &Job) -> Result<()> {
    if job.directory != directory || job.operation_id != operation {
        return Err(Error::refuse("invalid_receipt_ownership"));
    }
    Ok(())
}

// SPEC §15.3 / ADR 0044 §2: inspect argv, not artifact/source heuristics.
fn pip_index_urls(invocations: &[Invocation]) -> Result<std::collections::BTreeSet<&str>> {
    let mut indexes = std::collections::BTreeSet::new();
    for invocation in invocations {
        for (position, argument) in invocation.argv.iter().enumerate() {
            if matches!(argument.as_str(), "--index-url" | "--extra-index-url") {
                indexes.insert(
                    invocation
                        .argv
                        .get(position + 1)
                        .ok_or_else(|| Error::refuse("invalid_remote_origin"))?
                        .as_str(),
                );
            } else if let Some(url) = argument
                .strip_prefix("--index-url=")
                .or_else(|| argument.strip_prefix("--extra-index-url="))
            {
                indexes.insert(url);
            }
        }
    }
    Ok(indexes)
}

fn hash_bytes(bytes: &[u8], check: &dyn Fn() -> std::io::Result<()>) -> Result<String> {
    let mut hash = Sha256::new();
    for chunk in bytes.chunks(64 * 1024) {
        check()?;
        hash.update(chunk);
    }
    Ok(hex::encode(hash.finalize()))
}

/// Hash the canonical manifest without allocating another serialized copy.
fn manifest_digest(
    entries: &[safe_fs::Entry],
    check: &dyn Fn() -> std::io::Result<()>,
) -> Result<String> {
    struct Writer<'a> {
        hash: Sha256,
        check: &'a dyn Fn() -> std::io::Result<()>,
        remaining: usize,
    }
    impl std::io::Write for Writer<'_> {
        fn write(&mut self, mut bytes: &[u8]) -> std::io::Result<usize> {
            let length = bytes.len();
            while !bytes.is_empty() {
                if self.remaining == 0 {
                    (self.check)()?;
                    self.remaining = 64 * 1024;
                }
                let take = bytes.len().min(self.remaining);
                self.hash.update(&bytes[..take]);
                self.remaining -= take;
                bytes = &bytes[take..];
            }
            Ok(length)
        }
        fn flush(&mut self) -> std::io::Result<()> {
            (self.check)()
        }
    }
    check()?;
    let mut writer = Writer {
        hash: Sha256::new(),
        check,
        remaining: 64 * 1024,
    };
    if let Err(error) = serde_json::to_writer(&mut writer, entries) {
        // Preserve cancellation/deadline identity rather than wrapping it as JSON.
        check()?;
        return Err(error.into());
    }
    check()?;
    Ok(hex::encode(writer.hash.finalize()))
}

// ADR 0044 §2: measurement and every source fetch select the same Git
// environment, independently of the ordering of non-Git build invocations.
fn source_git_env(plan: &InstallPlan) -> Result<&BTreeMap<String, String>> {
    plan.invocations
        .iter()
        .find(|invocation| invocation.argv.first().is_some_and(|arg| arg == "git"))
        .map(|invocation| &invocation.env)
        .ok_or_else(|| git_version_refusal("unavailable"))
}

async fn measure_source_git(
    plan: &InstallPlan,
    runner: &mut process::Runner<'_>,
) -> Result<Option<String>> {
    if plan.spec.source.is_none() {
        return Ok(None);
    }
    let path = source_git_env(plan)?
        .get("PATH")
        .ok_or_else(|| git_version_refusal("unavailable"))?;
    let env = BTreeMap::from([("PATH".into(), path.clone())]);
    let cwd = runner.job.directory.clone();
    match runner
        .run(
            CommandPhase::PrerequisiteCheck,
            &["git".into(), "--version".into()],
            &cwd,
            &env,
        )
        .await
    {
        Ok(()) => {}
        Err(Error::Refused(reason)) if reason.starts_with("missing_prerequisite:") => {
            return Err(git_version_refusal("unavailable"));
        }
        Err(Error::Refused(reason)) if reason.starts_with("command_failed:") => {
            return Err(git_version_refusal("unknown"));
        }
        Err(error) => return Err(error),
    }
    let observed = String::from_utf8_lossy(&runner.last_output)
        .trim()
        .to_owned();
    require_pinned_git(&observed)?;
    Ok(Some(observed))
}

fn require_pinned_git(observed: &str) -> Result<()> {
    let found = observed
        .strip_prefix("git version ")
        .and_then(|version| version.split_whitespace().next())
        .unwrap_or("");
    let mut parts = found.split('.');
    let version = parts
        .next()
        .and_then(|major| major.parse::<u64>().ok())
        .zip(parts.next().and_then(|minor| minor.parse::<u64>().ok()));
    let patch = parts.next().and_then(|patch| {
        patch
            .split(|c: char| !c.is_ascii_digit())
            .next()?
            .parse::<u64>()
            .ok()
    });
    if let (Some((major, minor)), Some(patch)) = (version, patch) {
        if (major, minor) >= (2, 37) {
            return Ok(());
        }
        return Err(git_version_refusal(&format!("{major}.{minor}.{patch}")));
    }
    Err(git_version_refusal("unknown"))
}

fn git_version_refusal(found: &str) -> Error {
    Error::refuse(format!(
        "git_version_unsupported: found Git {found}; source staging requires Git >= 2.37.0"
    ))
}
// ADR 0044 §2: reject nonpublic destinations before handing declared indexes
// to standard-mode pip. Upstream code is still unsandboxed, as previewed.
async fn validate_index_addresses(
    origin: &str,
    host: &HostFacts,
    runner: &process::Runner<'_>,
) -> Result<()> {
    let url = reqwest::Url::parse(origin).map_err(|_| Error::refuse("invalid_remote_origin"))?;
    let hostname = url
        .host_str()
        .ok_or_else(|| Error::refuse("invalid_remote_origin"))?;
    let port = url
        .port_or_known_default()
        .ok_or_else(|| Error::refuse("invalid_remote_origin"))?;
    let addresses = tokio::select! {
        result = tokio::net::lookup_host((hostname, port)) => result?,
        _ = tokio::time::sleep_until(runner.deadline.into()) => return Err(Error::refuse("timeout")),
        _ = wait_cancel(runner) => return Err(Error::refuse("cancelled")),
    };
    let mut found = false;
    for address in addresses {
        found = true;
        spec::validate_origin_address(origin, address.ip(), host)
            .map_err(|error| Error::refuse(error.to_string()))?;
    }
    if !found {
        return Err(Error::refuse("remote_origin_unresolved"));
    }
    Ok(())
}

async fn wait_cancel(runner: &process::Runner<'_>) {
    loop {
        if runner.cancel.load(Ordering::Acquire)
            || runner.dir.open_file(Path::new("cancel.request")).is_ok()
        {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}
fn validate_wheel(dir: &safe_fs::Directory, document: &spec::EngineInstall) -> Result<PathBuf> {
    let expected = match document.engine {
        spec::Engine::Sglang => "sglang",
        spec::Engine::Vllm => "vllm",
        spec::Engine::Llamacpp => "llama_cpp_python",
        spec::Engine::Tensorfold => "tensorfold",
    };
    let wheels: Vec<_> = dir
        .entries_under(Path::new("wheels"), false, false)?
        .into_iter()
        .filter(|e| e.path.ends_with(".whl"))
        .collect();
    if wheels.len() != 1
        || wheels[0].symlink.is_some()
        || !wheels[0]
            .path
            .strip_prefix("wheels/")
            .is_some_and(|p| p.starts_with(&format!("{expected}-")) && !p.contains('/'))
    {
        return Err(Error::refuse("unexpected_built_wheel"));
    }
    Ok(PathBuf::from(&wheels[0].path))
}

const MAX_RECEIPT: u64 = 128 << 20;
fn read_complete(dir: &safe_fs::Directory, job: &Job) -> Result<Receipt> {
    let file = dir
        .open_file(Path::new("receipt.complete.json"))
        .map_err(Error::missing("invalid_install_receipt"))?;
    if file.metadata()?.len() > MAX_RECEIPT {
        return Err(Error::refuse("receipt_limit"));
    }
    let receipt: Receipt =
        serde_json::from_reader(std::io::BufReader::new(file.take(MAX_RECEIPT + 1)))?;
    validate_complete(receipt, job)
}

fn validate_complete(receipt: Receipt, job: &Job) -> Result<Receipt> {
    if receipt.schema_version != 1
        || receipt.operation_id != job.operation_id
        || receipt.spec_digest != job.spec_digest
        || receipt.plan_digest != job.plan_digest
        || receipt.result != State::Installed
        || receipt.manifest.is_empty()
    {
        return Err(Error::refuse("invalid_complete_receipt"));
    }
    Ok(receipt)
}

fn empty_receipt(plan: &InstallPlan, job: &Job) -> Receipt {
    Receipt {
        schema_version: 1,
        operation_id: job.operation_id.clone(),
        spec_digest: plan.spec_digest.clone(),
        plan_digest: plan.digest.clone(),
        lock_digest: plan.lock_digest.clone(),
        mode: plan.mode,
        limits: plan.limits.clone(),
        warnings: plan.warnings.clone(),
        inputs: Vec::new(),
        installed_packages: Vec::new(),
        toolchain: BTreeMap::new(),
        manifest: Vec::new(),
        build_log_sha256: digest(b""),
        build_log_truncated: false,
        result: job.state,
        settings: plan
            .invocations
            .iter()
            .find(|invocation| invocation.argv.first().is_none_or(|arg| arg != "git"))
            .map(|i| rebase_env(&i.env, &plan.destination, &job.directory))
            .unwrap_or_default(),
    }
}
fn finish_interrupted_receipt(dir: &safe_fs::Directory, job: &Job) -> Result<()> {
    let mut receipt = match dir.read(Path::new("receipt.incomplete.json"), 16 << 20) {
        Ok(bytes) => serde_json::from_slice(&bytes)?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let mut plan: InstallPlan =
                serde_json::from_slice(&dir.read(Path::new("plan.json"), 16 << 20)?)?;
            let claimed = std::mem::take(&mut plan.digest);
            let mut hash = Sha256::new();
            hash.update(b"keystone.engine-install.plan.v1\0");
            hash.update(serde_json::to_vec(&plan)?);
            if hex::encode(hash.finalize()) != job.plan_digest
                || claimed != job.plan_digest
                || plan.spec_digest != job.spec_digest
            {
                return Err(Error::refuse("stored_plan_mismatch"));
            }
            plan.digest = claimed;
            empty_receipt(&plan, job)
        }
        Err(error) => return Err(error.into()),
    };
    receipt.result = job.state;
    if inspect_reports(dir, &mut receipt).is_err() {
        receipt.warnings.push("Interrupted installer reports are incomplete; dependency hash coverage may be unknown.".into());
    }
    let log = match dir.read(Path::new("build.log"), 65536) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(error) => return Err(error.into()),
    };
    receipt.build_log_sha256 = digest(&log);
    receipt.build_log_truncated = log_truncated(&log);
    dir.write(
        Path::new("receipt.incomplete.json"),
        &serde_json::to_vec(&receipt)?,
    )?;
    Ok(())
}

fn log_truncated(log: &[u8]) -> bool {
    use keystone_adapters::engine_log::{LOG_OMITTED_LINE_MARKER, LOG_TRUNCATION_MARKER};
    [LOG_TRUNCATION_MARKER, LOG_OMITTED_LINE_MARKER]
        .into_iter()
        .any(|marker| {
            log.windows(marker.len())
                .any(|window| window == marker.as_bytes())
        })
}

fn package_key(name: &str) -> String {
    let mut key = String::with_capacity(name.len());
    for character in name.chars() {
        key.push(if matches!(character, '_' | '.') {
            '-'
        } else {
            character.to_ascii_lowercase()
        });
    }
    key
}

// ADR 0044 §4: installer reports establish origins/hashes, but the final
// environment's metadata establishes installed versions, including bootstrap tools.
fn inspect_distribution_metadata(
    dir: &safe_fs::Directory,
    document: &spec::EngineInstall,
    receipt: &mut Receipt,
) -> Result<()> {
    use std::io::BufRead;
    let version = &document
        .python
        .as_ref()
        .ok_or_else(|| Error::refuse("interpreter_unavailable"))?
        .version;
    let major_minor = version
        .rsplit_once('.')
        .ok_or_else(|| Error::refuse("invalid_python_version"))?
        .0;
    let directory_prefix = format!("python{major_minor}");
    let mut reported: BTreeMap<_, _> = std::mem::take(&mut receipt.installed_packages)
        .into_iter()
        .map(|package| (package_key(&package.name), package))
        .collect();
    let mut installed = BTreeMap::new();
    for entry in &receipt.manifest {
        let mut parts = entry.path.split('/');
        if parts.next() != Some("venv")
            || !parts.next().is_some_and(|p| p == "lib" || p == "lib64")
            || !parts
                .next()
                .is_some_and(|p| p.starts_with(&directory_prefix))
            || parts.next() != Some("site-packages")
            || !parts.next().is_some_and(|p| p.ends_with(".dist-info"))
            || parts.next() != Some("METADATA")
            || parts.next().is_some()
        {
            continue;
        }
        let mut reader =
            std::io::BufReader::new(dir.open_file(Path::new(&entry.path))?.take(1 << 20));
        let (mut name, mut version) = (None, None);
        let mut line = String::new();
        while reader.read_line(&mut line)? != 0 {
            if line.trim().is_empty() {
                break;
            }
            if let Some((key, value)) = line.split_once(':') {
                if key.eq_ignore_ascii_case("Name") {
                    name = Some(value.trim().to_owned());
                }
                if key.eq_ignore_ascii_case("Version") {
                    version = Some(value.trim().to_owned());
                }
            }
            if name.is_some() && version.is_some() {
                break;
            }
            line.clear();
        }
        let (name, version) = name
            .zip(version)
            .ok_or_else(|| Error::refuse("distribution_metadata_missing"))?;
        let key = package_key(&name);
        let prior = reported.remove(&key);
        let (origin, sha256) = match prior {
            Some(prior) if prior.version == version => (prior.origin, prior.sha256),
            _ => (None, None),
        };
        if key == "pip" {
            receipt.toolchain.insert("pip".into(), version.clone());
        }
        if installed
            .insert(
                key,
                InstalledPackage {
                    name,
                    version,
                    origin,
                    sha256,
                },
            )
            .is_some()
        {
            return Err(Error::refuse("duplicate_installed_distribution"));
        }
    }
    let expected = document
        .package
        .as_ref()
        .map(|p| p.name.as_str())
        .unwrap_or(match document.engine {
            spec::Engine::Sglang => "sglang",
            spec::Engine::Vllm => "vllm",
            spec::Engine::Llamacpp => "llama-cpp-python",
            spec::Engine::Tensorfold => "tensorfold",
        });
    let observed = installed
        .get(&package_key(expected))
        .ok_or_else(|| Error::refuse("installed_engine_missing"))?;
    if document
        .package
        .as_ref()
        .is_some_and(|package| package.version != observed.version)
    {
        return Err(Error::refuse("installed_version_mismatch"));
    }
    // ADR 0044 §2: later dependency resolution may replace earlier pins.
    // Verify every declared build input against the final installed metadata.
    for package in &document.build.packages {
        let installed = installed.get(&package_key(&package.name)).ok_or_else(|| {
            Error::refuse(format!("declared_build_package_missing: {}", package.name))
        })?;
        if installed.version != package.version {
            return Err(Error::refuse(format!(
                "declared_build_package_version_mismatch: {}",
                package.name
            )));
        }
    }
    receipt.installed_packages = installed.into_values().collect();
    Ok(())
}
