//! ADR 0044 / SPEC §§1.2, 4.2, 15.3: inert engine-install documents and plans.
//!
//! This module reads bounded local regular files only. It has no transport,
//! process runner, package importer, or installation writer. S3 must recheck the
//! retained input bytes and host facts before executing a confirmed plan.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs::File;
use std::io::Read;
use std::net::IpAddr;
use std::path::{Component, Path, PathBuf};

const DOCUMENT_BYTES: u64 = 1024 * 1024;
const INPUT_BYTES: u64 = 16 * 1024 * 1024;
const TOTAL_BYTES: usize = 64 * 1024 * 1024;

/// ADR 0044 §2: inspect wheel identity as bounded data, never import its code.
pub const WHEEL_METADATA_INSPECTION: &str = r#"import email.parser, re, sys, zipfile
try:
    with zipfile.ZipFile(sys.argv[1]) as wheel:
        entries = [entry for entry in wheel.infolist() if entry.filename.endswith(".dist-info/METADATA")]
        if len(entries) != 1 or entries[0].file_size > 1024 * 1024:
            raise ValueError("invalid metadata entry")
        with wheel.open(entries[0]) as source:
            data = source.read(1024 * 1024 + 1)
        if len(data) > 1024 * 1024:
            raise ValueError("oversized metadata")
    metadata = email.parser.BytesParser().parsebytes(data)
    names = metadata.get_all("Name", [])
    versions = metadata.get_all("Version", [])
    normalize = lambda name: re.sub(r"[-_.]+", "-", name).lower()
    if len(names) != 1 or len(versions) != 1:
        raise ValueError("ambiguous identity")
    if normalize(names[0]) != normalize(sys.argv[2]) or versions[0] != sys.argv[3]:
        raise ValueError("identity mismatch")
except Exception:
    print("artifact_wheel_identity_mismatch:" + sys.argv[2], file=sys.stderr)
    sys.exit(1)
"#;

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct InstallError(pub String);
type Result<T, E = InstallError> = std::result::Result<T, E>;
fn refuse<T>(message: impl Into<String>) -> Result<T> {
    Err(InstallError(message.into()))
}
fn hash(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

/// ADR 0044 §3: public confirmation digests use `sha256:<lowercase hex>`.
/// Accept the unambiguous bare spelling at input boundaries, never truncated,
/// uppercase or differently labelled hashes.
pub fn normalize_confirmation_digest(value: &str) -> Option<std::borrow::Cow<'_, str>> {
    let hex = value.strip_prefix("sha256:").unwrap_or(value);
    if !hex_pin(hex, 64) {
        return None;
    }
    Some(if hex.len() == value.len() {
        std::borrow::Cow::Owned(format!("sha256:{hex}"))
    } else {
        std::borrow::Cow::Borrowed(value)
    })
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Platform {
    pub os: String,
    pub arch: String,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Python {
    pub version: String,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Source {
    pub git: String,
    pub commit: String,
    pub subdirectory: Option<String>,
    pub tree_sha256: Option<String>,
    #[serde(default)]
    pub submodules: Vec<Submodule>,
}
/// ADR 0044: every nested checkout is explicit, never discovered from Git config.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Submodule {
    pub path: String,
    pub git: String,
    pub commit: String,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Artifact {
    pub url: String,
    pub bytes: u64,
    pub sha256: Option<String>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Package {
    pub name: String,
    pub version: String,
    pub index: String,
    pub artifact: Option<Artifact>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PackageIndex {
    pub id: String,
    pub url: String,
}
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    #[default]
    Standard,
    Strict,
}
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Install {
    #[serde(default)]
    pub mode: Mode,
    #[serde(default)]
    pub only_binary: bool,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FilePin {
    pub path: String,
    pub sha256: String,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Patch {
    pub path: String,
    pub sha256: String,
    pub strip: u8,
}
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Backend {
    PythonWheel,
    Cmake,
    NativeArchive,
}
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum BuildEnv {
    MaxJobs,
    CmakeBuildParallelLevel,
    NvccThreads,
    CargoBuildJobs,
    NinjaNumJobs,
    OmpNumThreads,
    TorchCudaArchList,
}
impl BuildEnv {
    fn name(self) -> &'static str {
        match self {
            Self::MaxJobs => "MAX_JOBS",
            Self::CmakeBuildParallelLevel => "CMAKE_BUILD_PARALLEL_LEVEL",
            Self::NvccThreads => "NVCC_THREADS",
            Self::CargoBuildJobs => "CARGO_BUILD_JOBS",
            Self::NinjaNumJobs => "NINJA_NUM_JOBS",
            Self::OmpNumThreads => "OMP_NUM_THREADS",
            Self::TorchCudaArchList => "TORCH_CUDA_ARCH_LIST",
        }
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResourceLimits {
    pub memory: String,
    pub swap: String,
    pub cpus: u32,
    pub timeout: String,
    pub disk: String,
    #[serde(default = "default_processes")]
    pub processes: u32,
}
fn default_processes() -> u32 {
    256
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Tool {
    pub name: ToolName,
    pub version: String,
}
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub enum ToolName {
    Git,
    Cmake,
    Ninja,
    Gcc,
    Clang,
    Rust,
    Cargo,
}
impl ToolName {
    fn name(self) -> &'static str {
        match self {
            Self::Git => "git",
            Self::Cmake => "cmake",
            Self::Ninja => "ninja",
            Self::Gcc => "gcc",
            Self::Clang => "clang",
            Self::Rust => "rust",
            Self::Cargo => "cargo",
        }
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CmakeOptions {
    pub build_type: BuildType,
    #[serde(default)]
    pub cuda: bool,
    #[serde(default)]
    pub cuda_architectures: Vec<u16>,
}
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub enum BuildType {
    Release,
    RelWithDebInfo,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Build {
    pub backend: Backend,
    #[serde(default)]
    pub env: BTreeMap<BuildEnv, String>,
    pub limits: ResourceLimits,
    #[serde(default)]
    pub tools: Vec<Tool>,
    #[serde(default)]
    pub packages: Vec<Package>,
    pub cmake: Option<CmakeOptions>,
}
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Prerequisites {
    pub cuda_toolkit: Option<String>,
    pub compiler: Option<Tool>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EngineInstall {
    pub schema_version: u32,
    pub kind: String,
    pub engine: Engine,
    pub platform: Platform,
    pub python: Option<Python>,
    pub source: Option<Source>,
    pub package: Option<Package>,
    pub archive: Option<Artifact>,
    #[serde(default)]
    pub package_indexes: Vec<PackageIndex>,
    #[serde(default)]
    pub install: Install,
    pub lock: Option<FilePin>,
    #[serde(default)]
    pub patches: Vec<Patch>,
    pub build: Build,
    #[serde(default)]
    pub prerequisites: Prerequisites,
}
// ADR 0031: installation does not widen the custom whole-command gate.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Engine {
    Sglang,
    Vllm,
    Llamacpp,
    Tensorfold,
    TensorrtLlm,
}

/// A strict lock is a complete, reachable dependency graph, not a constraints file.
/// Source/submodule entries are archive artifacts bound to full source commits.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StrictLock {
    pub schema_version: u32,
    pub platform: Platform,
    pub python: Option<Python>,
    pub roots: Vec<String>,
    pub artifacts: Vec<LockedArtifact>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LockedArtifact {
    pub id: String,
    pub role: ArtifactRole,
    pub name: String,
    pub version: String,
    pub url: String,
    pub origin: Option<String>,
    pub index: Option<String>,
    pub bytes: u64,
    pub sha256: String,
    pub path: Option<String>,
    #[serde(default)]
    pub dependencies: Vec<String>,
}
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ArtifactRole {
    Python,
    Source,
    Submodule,
    Archive,
    BuildTool,
    BuildDependency,
    RuntimeDependency,
}

#[derive(Debug, Clone)]
pub struct VerifiedPatch {
    pub declaration: Patch,
    pub bytes: Vec<u8>,
    pub targets: Vec<String>,
}
#[derive(Debug, Clone)]
pub struct VerifiedSpec {
    pub document: EngineInstall,
    pub patches: Vec<VerifiedPatch>,
    pub lock: Option<StrictLock>,
    pub spec_digest: String,
}

/// SPEC §15.3: duplicate keys are rejected before serde's closed field walk.
pub fn parse(text: &str) -> Result<EngineInstall> {
    if text.len() as u64 > DOCUMENT_BYTES {
        return refuse("engine document exceeds byte limit");
    }
    let value = crate::strict_yaml::build_bounded_value(text, 64)
        .map_err(|e| InstallError(e.to_string()))?;
    let spec: EngineInstall =
        serde_json::from_value(value).map_err(|e| InstallError(e.to_string()))?;
    validate(&spec)?;
    Ok(spec)
}

fn exact(version: &str) -> bool {
    static VERSION: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(
        r"^[0-9]+(?:\.[0-9]+)+(?:[-_.]?(?:a|b|rc|dev|post)[0-9]+|-[0-9A-Za-z]+(?:[.-][0-9A-Za-z]+)*)?(?:\+[0-9A-Za-z]+(?:[._-][0-9A-Za-z]+)*)?$"
    ).expect("exact version regex")
    });
    version.len() <= 128 && VERSION.is_match(version)
}
fn python_version(version: &str) -> bool {
    version.split('.').count() == 3
        && version
            .split('.')
            .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
}
fn hex_pin(pin: &str, length: usize) -> bool {
    pin.len() == length
        && pin
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}
fn identifier(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b))
}
fn package_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && name.as_bytes()[0].is_ascii_alphanumeric()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
}
// ADR 0044 / SPEC §15.3: raw paths and URLs must remain honest when displayed.
// Use one policy with the existing regex dependency's complete Unicode categories.
static HIDDEN: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
    regex::Regex::new(r"[\p{Cc}\p{Cf}]").expect("Unicode control and format categories")
});

fn https(url: &str) -> Result<()> {
    // SPEC §15.3 / ADR 0044: Git and HTTP must not interpret different origins.
    if url.trim() != url || HIDDEN.is_match(url) || url.contains('\\') {
        return refuse(
            "HTTPS origins cannot contain padding, control or format characters, or backslashes",
        );
    }
    let parsed =
        reqwest::Url::parse(url).map_err(|_| InstallError("invalid HTTPS origin".into()))?;
    if parsed.scheme() != "https"
        || parsed.host_str().is_none()
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.fragment().is_some()
        || parsed.query().is_some()
    {
        return refuse("origins must use HTTPS without credentials, query or fragment");
    }
    Ok(())
}
/// Portable paths: normal components only, including before a patch's strip.
pub fn relative_path(path: &str) -> Result<()> {
    if path.is_empty()
        || path.len() > 4096
        || path.contains(['\\', '\0', ':'])
        || HIDDEN.is_match(path)
        || path
            .split('/')
            .any(|p| p.is_empty() || p == "." || p == "..")
        || Path::new(path)
            .components()
            .any(|c| !matches!(c, Component::Normal(_)))
    {
        return refuse("paths must be relative and normalised, without parent components");
    }
    Ok(())
}
fn validate_artifact(a: &Artifact) -> Result<()> {
    https(&a.url)?;
    relative_path(a.url.rsplit('/').next().unwrap_or(""))?;
    if a.bytes == 0 || a.sha256.as_ref().is_some_and(|h| !hex_pin(h, 64)) {
        return refuse("invalid artifact size or SHA-256");
    }
    Ok(())
}
fn validate_package(p: &Package, indexes: &BTreeSet<&str>) -> Result<()> {
    if !package_name(&p.name) || !exact(&p.version) || !indexes.contains(p.index.as_str()) {
        return refuse("packages require a name, exact version and selected declared index");
    }
    if let Some(a) = &p.artifact {
        validate_artifact(a)?;
    }
    Ok(())
}
fn validate(spec: &EngineInstall) -> Result<()> {
    // SPEC R01/T49; ADR 0038: installation cannot offer a release-held engine.
    // Keep its decoder/backend, but share the gate lifted for registration.
    let engine = match spec.engine {
        Engine::Sglang => crate::engine_policy::Engine::Sglang,
        Engine::Vllm => crate::engine_policy::Engine::Vllm,
        Engine::Llamacpp => crate::engine_policy::Engine::Llamacpp,
        Engine::Tensorfold => crate::engine_policy::Engine::Tensorfold,
        Engine::TensorrtLlm => crate::engine_policy::Engine::TensorrtLlm,
    };
    crate::registration::check_release_availability(engine)
        .map_err(|error| InstallError(format!("{}: {}", error.code, error.detail)))?;
    if spec.schema_version != 1 || spec.kind != "engine_install" {
        return refuse("expected kind engine_install, schema_version 1");
    }
    if spec.platform.os != "linux" || !matches!(spec.platform.arch.as_str(), "aarch64" | "x86_64") {
        return refuse("unsupported installation platform");
    }
    if usize::from(spec.source.is_some())
        + usize::from(spec.package.is_some())
        + usize::from(spec.archive.is_some())
        != 1
    {
        return refuse("exactly one of source, package or archive is required");
    }
    if let Some(s) = &spec.source {
        https(&s.git)?;
        if !hex_pin(&s.commit, 40) {
            return refuse("source commit must be a full 40-character lowercase object ID");
        }
        if let Some(p) = &s.subdirectory {
            relative_path(p)?;
        }
        if s.tree_sha256.as_ref().is_some_and(|h| !hex_pin(h, 64)) {
            return refuse("invalid source tree SHA-256");
        }
        if s.submodules.len() > 128 {
            return refuse("too many explicit submodules");
        }
        let mut paths = BTreeSet::new();
        for submodule in &s.submodules {
            relative_path(&submodule.path)?;
            https(&submodule.git)?;
            if !hex_pin(&submodule.commit, 40)
                || !paths.insert(&submodule.path)
                || submodule
                    .path
                    .split('/')
                    .any(|p| p.eq_ignore_ascii_case(".git"))
            {
                return refuse("submodules require unique safe paths and full immutable commits");
            }
        }
    }
    let mut indexes = BTreeSet::new();
    for i in &spec.package_indexes {
        https(&i.url)?;
        if !identifier(&i.id) || !indexes.insert(i.id.as_str()) {
            return refuse("invalid or duplicate package index ID");
        }
    }
    for p in spec.package.iter().chain(&spec.build.packages) {
        validate_package(p, &indexes)?;
    }
    let mut names = BTreeSet::new();
    for p in &spec.build.packages {
        if !names.insert(p.name.to_ascii_lowercase().replace(['_', '.'], "-")) {
            return refuse("duplicate build package");
        }
    }
    let mut tools = BTreeSet::new();
    for t in spec
        .build
        .tools
        .iter()
        .chain(spec.prerequisites.compiler.iter())
    {
        if !exact(&t.version) || !tools.insert(t.name) {
            return refuse("tools require unique names and exact versions");
        }
    }
    if spec
        .prerequisites
        .cuda_toolkit
        .as_ref()
        .is_some_and(|v| !exact(v))
    {
        return refuse("CUDA prerequisite must be an exact version");
    }
    if spec
        .prerequisites
        .compiler
        .as_ref()
        .is_some_and(|t| !matches!(t.name, ToolName::Gcc | ToolName::Clang))
    {
        return refuse("compiler prerequisite must name gcc or clang");
    }
    match spec.build.backend {
        Backend::PythonWheel => {
            if spec.package_indexes.is_empty() {
                return refuse("python_wheel requires explicitly declared indexes");
            }
            if spec.source.is_some() && !spec.build.packages.iter().any(|p| p.name == "build") {
                return refuse("source wheel builds require an exact declared build frontend");
            }
            if !spec
                .python
                .as_ref()
                .is_some_and(|p| python_version(&p.version))
                || spec.archive.is_some()
                || spec.build.cmake.is_some()
            {
                return refuse(
                    "python_wheel requires an exact Python interpreter and a source or package",
                );
            }
        }
        Backend::Cmake => {
            if spec.source.is_none()
                || spec.build.cmake.is_none()
                || spec.python.is_some()
                || spec.package.is_some()
                || !spec.build.packages.is_empty()
                || !spec.package_indexes.is_empty()
                || spec.build.env.contains_key(&BuildEnv::TorchCudaArchList)
            {
                return refuse(
                    "cmake requires source and closed cmake options, without Python fields",
                );
            }
            if !spec.build.tools.iter().any(|t| t.name == ToolName::Cmake) {
                return refuse("cmake requires its exact tool version");
            }
            if spec
                .build
                .cmake
                .as_ref()
                .is_some_and(|c| c.cuda_architectures.contains(&0))
            {
                return refuse("invalid CUDA architecture");
            }
        }
        Backend::NativeArchive => {
            if spec.archive.is_none()
                || spec.python.is_some()
                || spec.build.cmake.is_some()
                || !spec.build.packages.is_empty()
                || !spec.package_indexes.is_empty()
                || !spec.build.tools.is_empty()
                || !spec.build.env.is_empty()
            {
                return refuse("native_archive requires an archive and no build or Python inputs");
            }
        }
    }
    if spec.install.only_binary && spec.build.backend != Backend::PythonWheel {
        return refuse("only_binary is a Python package installation policy");
    }
    if let Some(a) = &spec.archive {
        validate_artifact(a)?;
    }
    for (key, value) in &spec.build.env {
        if *key == BuildEnv::TorchCudaArchList {
            if value.is_empty()
                || value.len() > 128
                || !value.split(';').all(|v| {
                    let v = v.strip_suffix("+PTX").unwrap_or(v);
                    v.split('.').count() == 2
                        && v.split('.')
                            .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
                })
            {
                return refuse("invalid TORCH_CUDA_ARCH_LIST");
            }
        } else if value.parse::<u32>().ok().is_none_or(|v| v == 0) {
            return refuse("build parallelism must be a positive integer");
        }
    }
    spec.build.limits.resolve()?;
    if spec.patches.len() > 128 {
        return refuse("too many patches");
    }
    let mut paths = BTreeSet::new();
    for p in &spec.patches {
        relative_path(&p.path)?;
        if spec.source.is_none()
            || !hex_pin(&p.sha256, 64)
            || p.strip > 16
            || !paths.insert(&p.path)
        {
            return refuse("patches require pinned source, unique paths, SHA-256 and strip 0..16");
        }
    }
    match (spec.install.mode, &spec.lock) {
        (Mode::Strict, Some(lock)) => {
            relative_path(&lock.path)?;
            if !hex_pin(&lock.sha256, 64) {
                return refuse("invalid lock SHA-256");
            }
        }
        (Mode::Strict, None) => return refuse("strict mode requires a complete hashed lock"),
        (Mode::Standard, Some(_)) => return refuse("a lock is only valid in strict mode"),
        _ => {}
    }
    Ok(())
}
fn quantity(value: &str, duration: bool) -> Result<u64> {
    let units: &[(&str, u64)] = if duration {
        &[("s", 1), ("m", 60), ("h", 3600)]
    } else {
        &[
            ("KiB", 1024),
            ("MiB", 1024 * 1024),
            ("GiB", 1024 * 1024 * 1024),
            ("TiB", 1024_u64.pow(4)),
            ("B", 1),
        ]
    };
    for (suffix, scale) in units {
        if let Some(n) = value.strip_suffix(suffix) {
            return n
                .parse::<u64>()
                .ok()
                .and_then(|n| n.checked_mul(*scale))
                .ok_or_else(|| InstallError("invalid integer resource quantity".into()));
        }
    }
    refuse("resource quantities require integer byte units or s/m/h")
}
impl ResourceLimits {
    fn resolve(&self) -> Result<Limits> {
        let l = Limits {
            memory: quantity(&self.memory, false)?,
            swap: quantity(&self.swap, false)?,
            cpus: self.cpus,
            timeout: quantity(&self.timeout, true)?,
            disk: quantity(&self.disk, false)?,
            processes: self.processes,
        };
        if l.memory == 0 || l.cpus == 0 || l.timeout == 0 || l.disk == 0 || l.processes == 0 {
            return refuse("resource limits must be positive (swap may be zero)");
        }
        Ok(l)
    }
}

// SPEC §15.3 / ADR 0044: open every relative component without following links;
// O_NONBLOCK avoids blocking on a FIFO before checking the descriptor type.
#[cfg(unix)]
fn read_input(root: &Path, path: &str, limit: u64) -> Result<Vec<u8>> {
    use std::ffi::CString;
    use std::os::fd::{AsRawFd, FromRawFd};
    relative_path(path)?;
    let mut directory = File::open(root).map_err(|e| InstallError(e.to_string()))?;
    let parts: Vec<_> = path.split('/').collect();
    for (n, part) in parts.iter().enumerate() {
        let part = CString::new(*part).map_err(|e| InstallError(e.to_string()))?;
        let last = n + 1 == parts.len();
        let flags = libc::O_RDONLY
            | libc::O_CLOEXEC
            | libc::O_NOFOLLOW
            | libc::O_NONBLOCK
            | if last { 0 } else { libc::O_DIRECTORY };
        // SAFETY: the directory descriptor and NUL-terminated component are live;
        // ownership of a successful new descriptor is immediately transferred.
        let fd = unsafe { libc::openat(directory.as_raw_fd(), part.as_ptr(), flags) };
        if fd < 0 {
            return refuse(format!(
                "unsafe or unreadable input {path}: {}",
                std::io::Error::last_os_error()
            ));
        }
        let file = unsafe { File::from_raw_fd(fd) };
        if last {
            let metadata = file.metadata().map_err(|e| InstallError(e.to_string()))?;
            if !metadata.is_file() || metadata.len() > limit {
                return refuse("input must be a bounded regular file");
            }
            let mut bytes = Vec::with_capacity(metadata.len() as usize);
            file.take(limit + 1)
                .read_to_end(&mut bytes)
                .map_err(|e| InstallError(e.to_string()))?;
            if bytes.len() as u64 > limit {
                return refuse("input grew beyond byte limit");
            }
            return Ok(bytes);
        }
        directory = file;
    }
    refuse("empty input path")
}
#[cfg(not(unix))]
fn read_input(_: &Path, _: &str, _: u64) -> Result<Vec<u8>> {
    refuse("safe installation-input reading is unsupported on this platform")
}

/// Read and retain verified patch bytes, never recipe scripts or source code.
pub fn load(path: &Path) -> Result<VerifiedSpec> {
    let root = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let name = path
        .file_name()
        .and_then(|p| p.to_str())
        .ok_or_else(|| InstallError("invalid spec filename".into()))?;
    let bytes = read_input(root, name, DOCUMENT_BYTES)?;
    let document = parse(std::str::from_utf8(&bytes).map_err(|e| InstallError(e.to_string()))?)?;
    let mut patches = Vec::with_capacity(document.patches.len());
    let mut total = bytes.len();
    for p in &document.patches {
        let bytes = read_input(root, &p.path, INPUT_BYTES)?;
        total += bytes.len();
        if total > TOTAL_BYTES {
            return refuse("installation inputs exceed aggregate byte limit");
        }
        if hash(&bytes) != p.sha256 {
            return refuse(format!("patch SHA-256 mismatch: {}", p.path));
        }
        let targets = patch_targets(&bytes, p.strip)?;
        patches.push(VerifiedPatch {
            declaration: p.clone(),
            bytes,
            targets,
        });
    }
    let lock = if let Some(pin) = &document.lock {
        let bytes = read_input(root, &pin.path, INPUT_BYTES)?;
        if total + bytes.len() > TOTAL_BYTES {
            return refuse("installation inputs exceed aggregate byte limit");
        }
        if hash(&bytes) != pin.sha256 {
            return refuse("lock SHA-256 mismatch");
        }
        // The strict YAML event reader also accepts JSON, rejecting duplicate
        // keys that serde_json alone would otherwise silently overwrite.
        let text = std::str::from_utf8(&bytes).map_err(|e| InstallError(e.to_string()))?;
        let value = crate::strict_yaml::build_bounded_value(text, 64)
            .map_err(|e| InstallError(e.to_string()))?;
        let lock: StrictLock =
            serde_json::from_value(value).map_err(|e| InstallError(e.to_string()))?;
        validate_lock(&document, &lock)?;
        Some(lock)
    } else {
        None
    };
    let spec_digest =
        hash(&serde_json::to_vec(&document).map_err(|e| InstallError(e.to_string()))?);
    Ok(VerifiedSpec {
        document,
        patches,
        lock,
        spec_digest,
    })
}

fn artifact_filename(artifact: &LockedArtifact) -> String {
    let name = artifact.url.rsplit('/').next().unwrap_or("artifact");
    format!("{}/{name}", artifact.id)
}
fn package_filename(package: &Package) -> String {
    package
        .artifact
        .as_ref()
        .map(|artifact| {
            format!(
                "{}/{}",
                package.name,
                artifact.url.rsplit('/').next().unwrap_or("artifact")
            )
        })
        .unwrap_or_else(|| package.name.clone())
}
fn stripped(path: &str, strip: u8) -> Result<Option<String>> {
    if path == "/dev/null" {
        return Ok(None);
    }
    relative_path(path)?;
    let target = path
        .split('/')
        .skip(usize::from(strip))
        .collect::<Vec<_>>()
        .join("/");
    if target
        .split('/')
        .any(|p| matches!(p, ".git" | ".hg" | ".svn"))
    {
        return refuse("patches cannot target source-control metadata");
    }
    relative_path(&target)?;
    Ok(Some(target))
}
// ADR 0044 / ADR 0045: bound offline verification work, including repeated
// headers for the same file. With at most 128 patches, a document has at most
// 131072 target entries; each patch scan is at most INPUT_BYTES.
const PATCH_FILES: usize = 1024;
const PATCH_TARGETS: usize = 1024;
/// Walk every target of every diff; reject binary, rename and symlink patches.
pub fn patch_targets(bytes: &[u8], strip: u8) -> Result<Vec<String>> {
    if bytes.len() as u64 > INPUT_BYTES {
        return refuse("patch exceeds byte limit");
    }
    let text = std::str::from_utf8(bytes)
        .map_err(|_| InstallError("binary patches are unsupported".into()))?;
    if text.contains('\0')
        || text.lines().any(|l| {
            l == "GIT binary patch" || l.starts_with("Binary files ") || l.ends_with(" 120000")
        })
    {
        return refuse("binary or symlink patches are unsupported");
    }
    let mut targets = Vec::new();
    let mut seen_targets = HashSet::new();
    let mut files = 0;
    let mut old: Option<Option<String>> = None;
    let mut pair: Option<(String, String)> = None;
    let mut hunks = 0;
    let mut remaining = (0_u64, 0_u64);
    for line in text.lines() {
        if remaining != (0, 0) {
            let (a, b) = match line.as_bytes().first() {
                Some(b' ') => (1, 1),
                Some(b'-') => (1, 0),
                Some(b'+') => (0, 1),
                Some(b'\\') if line == "\\ No newline at end of file" => continue,
                _ => return refuse("invalid unified patch hunk"),
            };
            if remaining.0 < a || remaining.1 < b {
                return refuse("invalid patch hunk counts");
            }
            remaining.0 -= a;
            remaining.1 -= b;
            continue;
        }
        if let Some(paths) = line.strip_prefix("diff --git ") {
            if old.is_some() || pair.is_some() {
                return refuse("incomplete patch target headers");
            }
            let fields: Vec<_> = paths.split(' ').collect();
            if fields.len() != 2 {
                return refuse("quoted or ambiguous patch paths are unsupported");
            }
            stripped(fields[0], strip)?;
            stripped(fields[1], strip)?;
            pair = Some((fields[0].into(), fields[1].into()));
        } else if let Some(path) = line.strip_prefix("--- ") {
            if old.is_some() {
                return refuse("repeated old patch target");
            }
            let path = path.split('\t').next().unwrap_or(path);
            if let Some((expected, _)) = &pair {
                if path != "/dev/null" && path != expected {
                    return refuse("patch target header mismatch");
                }
            }
            old = Some(stripped(path, strip)?);
        } else if let Some(path) = line.strip_prefix("+++ ") {
            files += 1;
            if files > PATCH_FILES {
                return refuse("patch exceeds file limit");
            }
            let previous = old
                .take()
                .ok_or_else(|| InstallError("missing old patch target".into()))?;
            let path = path.split('\t').next().unwrap_or(path);
            if let Some((_, expected)) = pair.take() {
                if path != "/dev/null" && path != expected {
                    return refuse("patch target header mismatch");
                }
            }
            let next = stripped(path, strip)?;
            if previous.is_none() && next.is_none() {
                return refuse("patch has no target");
            }
            for target in previous.into_iter().chain(next) {
                if seen_targets.insert(target.clone()) {
                    targets.push(target);
                    if targets.len() > PATCH_TARGETS {
                        return refuse("patch exceeds target limit");
                    }
                }
            }
        } else if let Some(header) = line.strip_prefix("@@ ") {
            if old.is_some() || pair.is_some() || targets.is_empty() {
                return refuse("hunk before patch targets");
            }
            let fields: Vec<_> = header.split(' ').collect();
            if fields.len() < 3 || fields[2] != "@@" {
                return refuse("invalid hunk header");
            }
            let count = |field: &str, prefix: char| -> Result<u64> {
                let field = field
                    .strip_prefix(prefix)
                    .ok_or_else(|| InstallError("invalid hunk range".into()))?;
                let (start, count) = field.split_once(',').unwrap_or((field, "1"));
                start
                    .parse::<u64>()
                    .map_err(|_| InstallError("invalid hunk start".into()))?;
                count
                    .parse::<u64>()
                    .map_err(|_| InstallError("invalid hunk count".into()))
            };
            remaining = (count(fields[0], '-')?, count(fields[1], '+')?);
            hunks += 1;
        } else if line.is_empty()
            || line.starts_with("index ")
            || line == "new file mode 100644"
            || line == "new file mode 100755"
            || line == "deleted file mode 100644"
            || line == "deleted file mode 100755"
            || line == "\\ No newline at end of file"
        {
            // Closed metadata subset; rename/copy/mode/symlink hooks are refused.
        } else {
            return refuse("unsupported patch metadata or malformed unified patch");
        }
    }
    if remaining != (0, 0) || old.is_some() || pair.is_some() || targets.is_empty() || hunks == 0 {
        return refuse("incomplete unified patch");
    }
    Ok(targets)
}

#[cfg(test)]
mod patch_security_regressions {
    use super::*;

    #[test]
    fn t57_t58_patch_many_headers_refused_before_hunk_scan() {
        // ADR 0044 / ADR 0045: reject header floods, even with no hunks.
        for distinct in [false, true] {
            let mut patch = String::new();
            for n in 0..100_000 {
                let name = if distinct { n } else { 0 };
                patch.push_str(&format!("--- a/f{name}\n+++ b/f{name}\n"));
            }
            let error = patch_targets(patch.as_bytes(), 1).unwrap_err();
            assert_eq!(error.0, "patch exceeds file limit");
        }
    }

    #[test]
    fn t57_t58_patch_target_and_byte_limits() {
        // ADR 0044 / ADR 0045: both sides count toward the target budget.
        let mut patch = String::new();
        for n in 0..=PATCH_TARGETS / 2 {
            patch.push_str(&format!("--- a/old{n}\n+++ b/new{n}\n"));
        }
        assert_eq!(
            patch_targets(patch.as_bytes(), 1).unwrap_err().0,
            "patch exceeds target limit"
        );
        assert_eq!(
            patch_targets(&vec![b'\n'; INPUT_BYTES as usize + 1], 1)
                .unwrap_err()
                .0,
            "patch exceeds byte limit"
        );
    }
}

fn validate_lock(spec: &EngineInstall, lock: &StrictLock) -> Result<()> {
    if lock.schema_version != 1
        || lock.platform != spec.platform
        || lock.python.as_ref().map(|p| &p.version) != spec.python.as_ref().map(|p| &p.version)
        || lock.artifacts.is_empty()
        || lock.artifacts.len() > 4096
        || lock.roots.is_empty()
    {
        return refuse("strict lock must cover the exact platform and interpreter");
    }
    let mut entries = BTreeMap::new();
    let indexes: BTreeSet<_> = spec.package_indexes.iter().map(|i| i.id.as_str()).collect();
    for a in &lock.artifacts {
        https(&a.url)?;
        relative_path(a.url.rsplit('/').next().unwrap_or(""))?;
        if !identifier(&a.id)
            || !package_name(&a.name)
            || !hex_pin(&a.sha256, 64)
            || a.bytes == 0
            || entries.insert(a.id.as_str(), a).is_some()
        {
            return refuse("strict artifacts require unique IDs, size and SHA-256");
        }
        match a.role {
            ArtifactRole::Source | ArtifactRole::Submodule => {
                if !hex_pin(&a.version, 40) || a.index.is_some() || a.origin.is_none() {
                    return refuse(
                        "locked sources require full immutable commits and originating repository",
                    );
                }
                if a.role == ArtifactRole::Submodule && a.path.is_none() {
                    return refuse("locked submodule needs its source-relative path");
                }
            }
            ArtifactRole::Python => {
                if !python_version(&a.version) || a.index.is_some() {
                    return refuse("locked interpreter requires its exact version");
                }
            }
            _ => {
                if !exact(&a.version) {
                    return refuse("locked dependencies require exact versions");
                }
            }
        }
        if let Some(origin) = &a.origin {
            https(origin)?;
        }
        if let Some(p) = &a.path {
            relative_path(p)?;
        }
        if matches!(
            a.role,
            ArtifactRole::RuntimeDependency | ArtifactRole::BuildDependency
        ) && !a
            .index
            .as_ref()
            .is_some_and(|i| indexes.contains(i.as_str()))
        {
            return refuse("locked packages must identify a declared originating index");
        }
        if a.index
            .as_ref()
            .is_some_and(|i| !indexes.contains(i.as_str()))
        {
            return refuse("unknown lock index");
        }
    }
    let mut visited = BTreeSet::new();
    let mut pending = lock.roots.iter().map(String::as_str).collect::<Vec<_>>();
    while let Some(id) = pending.pop() {
        let entry = entries
            .get(id)
            .ok_or_else(|| InstallError("strict lock has a missing dependency".into()))?;
        if visited.insert(id) {
            pending.extend(entry.dependencies.iter().map(String::as_str));
        }
    }
    if visited.len() != entries.len() {
        return refuse("strict lock includes unreachable artifacts");
    }
    let covers = |role, name: &str, version: &str| {
        lock.artifacts
            .iter()
            .any(|a| a.role == role && a.name == name && a.version == version)
    };
    if let Some(p) = &spec.python {
        if !lock
            .artifacts
            .iter()
            .any(|a| a.role == ArtifactRole::Python && a.version == p.version)
        {
            return refuse("strict lock omits interpreter artifact");
        }
    }
    if let Some(s) = &spec.source {
        if !lock.artifacts.iter().any(|a| {
            a.role == ArtifactRole::Source
                && a.version == s.commit
                && a.origin.as_ref() == Some(&s.git)
        }) {
            return refuse("strict lock omits pinned source origin");
        }
        for submodule in &s.submodules {
            if !lock.artifacts.iter().any(|a| {
                a.role == ArtifactRole::Submodule
                    && a.version == submodule.commit
                    && a.origin.as_ref() == Some(&submodule.git)
                    && a.path.as_ref() == Some(&submodule.path)
            }) {
                return refuse("strict lock omits or changes a declared submodule");
            }
        }
    }
    let mut submodule_paths = BTreeSet::new();
    for a in lock
        .artifacts
        .iter()
        .filter(|a| a.role == ArtifactRole::Submodule)
    {
        if !submodule_paths.insert(a.path.as_deref().expect("validated path"))
            || !spec.source.as_ref().is_some_and(|s| {
                s.submodules.iter().any(|submodule| {
                    a.path.as_ref() == Some(&submodule.path)
                        && a.origin.as_ref() == Some(&submodule.git)
                        && a.version == submodule.commit
                })
            })
        {
            return refuse("strict lock contains duplicate or undeclared submodules");
        }
    }
    for p in spec.package.iter().chain(&spec.build.packages) {
        let role = if spec
            .package
            .as_ref()
            .is_some_and(|main| std::ptr::eq(main, p))
        {
            ArtifactRole::RuntimeDependency
        } else {
            ArtifactRole::BuildDependency
        };
        if !lock.artifacts.iter().any(|a| {
            a.role == role
                && a.name == p.name
                && a.version == p.version
                && a.index.as_ref() == Some(&p.index)
                && p.artifact.as_ref().is_none_or(|expected| {
                    a.url == expected.url
                        && a.bytes == expected.bytes
                        && expected.sha256.as_ref().is_none_or(|h| h == &a.sha256)
                })
        }) {
            return refuse("strict lock omits or changes a declared package");
        }
    }
    for t in spec
        .build
        .tools
        .iter()
        .chain(spec.prerequisites.compiler.iter())
    {
        if !covers(ArtifactRole::BuildTool, t.name.name(), &t.version) {
            return refuse("strict lock omits a declared build tool");
        }
    }
    if let Some(expected) = &spec.archive {
        if !lock.artifacts.iter().any(|a| {
            a.role == ArtifactRole::Archive
                && a.url == expected.url
                && a.bytes == expected.bytes
                && expected.sha256.as_ref().is_none_or(|h| h == &a.sha256)
        }) {
            return refuse("strict lock omits native archive");
        }
    }
    Ok(())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PythonAvailable {
    pub version: String,
    pub executable: PathBuf,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Limits {
    pub memory: u64,
    pub swap: u64,
    pub cpus: u32,
    pub timeout: u64,
    pub disk: u64,
    pub processes: u32,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HostFacts {
    pub platform: Platform,
    pub python: Option<PythonAvailable>,
    pub policy: Limits,
    pub cgroup_available: bool,
    pub strict_sandbox_available: bool,
    pub install_root: PathBuf,
    pub home: PathBuf,
    /// Host-selected tool locations, never an inherited build environment.
    #[serde(default)]
    pub tool_directories: Vec<PathBuf>,
    /// Exact canonical HTTPS origins explicitly permitted to use non-public mirrors.
    #[serde(default)]
    pub allowed_mirror_origins: Vec<String>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Download {
    pub origin: String,
    pub identity: String,
    pub bytes: Option<u64>,
    pub expected_sha256: Option<String>,
    pub hash_status: String,
    pub destination: PathBuf,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HashObservation {
    pub expected: Option<String>,
    pub observed: String,
}
/// ADR 0044: absent independent hashes are honest unknowns, not mismatches.
/// S3 calls this on downloaded bytes before using an artifact.
pub fn verify_artifact(bytes: &[u8], expected: Option<&str>) -> Result<HashObservation> {
    let observed = hash(bytes);
    if expected.is_some_and(|pin| !hex_pin(pin, 64) || pin != observed) {
        return refuse("artifact SHA-256 mismatch");
    }
    Ok(HashObservation {
        expected: expected.map(str::to_owned),
        observed,
    })
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Invocation {
    pub argv: Vec<String>,
    pub cwd: PathBuf,
    pub env: BTreeMap<String, String>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlannedPatch {
    pub path: String,
    pub sha256: String,
    pub strip: u8,
    pub targets: Vec<String>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InstallPlan {
    pub schema_version: u32,
    pub spec_digest: String,
    /// ADR 0044 §3: only an operation-bound plan can authorize execution.
    #[serde(default)]
    pub operation: Option<String>,
    pub lock_digest: Option<String>,
    pub spec: EngineInstall,
    pub host: HostFacts,
    pub mode: Mode,
    pub destination: PathBuf,
    pub downloads: Vec<Download>,
    pub invocations: Vec<Invocation>,
    pub patches: Vec<PlannedPatch>,
    pub limits: Limits,
    pub memory_enforcement: String,
    pub network_during_build: bool,
    pub dependency_resolution: String,
    pub warnings: Vec<String>,
    pub digest: String,
}
fn normal_absolute(path: &Path) -> bool {
    path.is_absolute()
        && path.to_str().is_some_and(|s| {
            !s.contains(['\\', '\0'])
                && s.split('/')
                    .skip(1)
                    .all(|p| !p.is_empty() && p != "." && p != "..")
        })
        && path
            .components()
            .all(|c| matches!(c, Component::RootDir | Component::Normal(_)))
}

fn sandbox_tool_path(path: &Path) -> bool {
    ["/usr", "/bin", "/sbin", "/lib", "/lib64"]
        .iter()
        .any(|root| path.starts_with(root))
}

fn valid_tool_path(path: &Path) -> bool {
    normal_absolute(path)
        && path
            .to_str()
            .is_some_and(|s| !s.contains(':') && !s.chars().any(char::is_control))
}

/// ADR 0044 §§2, 4: execution preflight, deliberately separate from pure preview.
/// The worker repeats this using its executing uid before resolving any tool.
#[cfg(unix)]
pub fn validate_tool_directories(host: &HostFacts, uid: u32, mode: Mode) -> Result<()> {
    use std::os::unix::fs::MetadataExt;
    let directories = host.tool_directories.iter().map(PathBuf::as_path).chain(
        [Path::new("/usr/bin"), Path::new("/bin")]
            .into_iter()
            .filter(|_| host.tool_directories.is_empty()),
    );
    for path in directories {
        if !valid_tool_path(path) {
            return refuse(
                "tool directories must be normal absolute host paths without PATH separators",
            );
        }
        let metadata = std::fs::metadata(path)
            .map_err(|e| InstallError(format!("tool directory unavailable: {e}")))?;
        if !metadata.is_dir()
            || (metadata.uid() != 0 && metadata.uid() != uid)
            || metadata.mode() & 0o022 != 0
        {
            return refuse("tool directories must be user/root-owned directories without group/world write access");
        }
        if mode == Mode::Strict
            && (!sandbox_tool_path(path)
                || !sandbox_tool_path(
                    &std::fs::canonicalize(path)
                        .map_err(|e| InstallError(format!("tool directory unavailable: {e}")))?,
                ))
        {
            return refuse("strict tool directory is unreachable in the filesystem sandbox");
        }
    }
    Ok(())
}

#[cfg(not(unix))]
pub fn validate_tool_directories(_: &HostFacts, _: u32, _: Mode) -> Result<()> {
    refuse("safe tool-directory validation is unsupported on this platform")
}

fn public_origin_address(address: IpAddr) -> bool {
    match address {
        IpAddr::V4(ip) => {
            let [a, b, _, _] = ip.octets();
            !ip.is_private()
                && !ip.is_loopback()
                && !ip.is_link_local()
                && !ip.is_unspecified()
                && !ip.is_broadcast()
                && !ip.is_documentation()
                && !ip.is_multicast()
                && a != 0
                && a < 240
                && !(a == 100 && (64..=127).contains(&b))
                && !(a == 198 && (18..=19).contains(&b))
                && !(a == 192 && b == 0)
        }
        IpAddr::V6(ip) => {
            if let Some(mapped) = ip.to_ipv4_mapped() {
                return public_origin_address(IpAddr::V4(mapped));
            }
            let segments = ip.segments();
            // ADR 0044 §2: transition mechanisms must not disguise private IPv4.
            let embedded = if segments[..6] == [0x64, 0xff9b, 0, 0, 0, 0]
                || segments[..6] == [0, 0, 0, 0, 0, 0]
            {
                Some((segments[6], segments[7]))
            } else if segments[0] == 0x2002 {
                Some((segments[1], segments[2]))
            } else {
                None
            };
            if let Some((high, low)) = embedded {
                let [a, b] = high.to_be_bytes();
                let [c, d] = low.to_be_bytes();
                return public_origin_address(IpAddr::V4(std::net::Ipv4Addr::new(a, b, c, d)));
            }
            !ip.is_loopback()
                && !ip.is_unspecified()
                && !ip.is_multicast()
                && segments[0] & 0xfe00 != 0xfc00
                && segments[0] & 0xffc0 != 0xfe80
                && segments[0] & 0xffc0 != 0xfec0
                && segments[..4] != [0x100, 0, 0, 0]
                && segments[..2] != [0x2001, 0]
                && !(segments[0] == 0x2001 && segments[1] == 0x0db8)
                && segments[..3] != [0x64, 0xff9b, 1]
                && segments[..3] != [0x2001, 2, 0]
                && !(segments[0] == 0x2001 && segments[1] & 0xfff0 == 0x10)
                && !(segments[0] == 0x2001 && segments[1] & 0xfff0 == 0x20)
                && !(segments[0] == 0x3fff && segments[1] & 0xf000 == 0)
                && segments[0] != 0x5f00
        }
    }
}

#[cfg(test)]
mod address_security_regressions {
    use super::*;

    #[test]
    fn t56_special_use_ipv6_prefix_boundaries() {
        // ADR 0044 §2 / SPEC §15.3: reject the complete named prefixes.
        for (first, last, before, after) in [
            (
                "64:ff9b:1::",
                "64:ff9b:1:ffff:ffff:ffff:ffff:ffff",
                "64:ff9b:0:ffff:ffff:ffff:ffff:ffff",
                "64:ff9b:2::",
            ),
            (
                "2001:2::",
                "2001:2:0:ffff:ffff:ffff:ffff:ffff",
                "2001:1:ffff:ffff:ffff:ffff:ffff:ffff",
                "2001:2:1::",
            ),
            (
                "2001:10::",
                "2001:1f:ffff:ffff:ffff:ffff:ffff:ffff",
                "2001:f:ffff:ffff:ffff:ffff:ffff:ffff",
                "2001:20::",
            ),
            (
                "2001:20::",
                "2001:2f:ffff:ffff:ffff:ffff:ffff:ffff",
                "2001:1f:ffff:ffff:ffff:ffff:ffff:ffff",
                "2001:30::",
            ),
            (
                "3fff::",
                "3fff:fff:ffff:ffff:ffff:ffff:ffff:ffff",
                "3ffe:ffff:ffff:ffff:ffff:ffff:ffff:ffff",
                "3fff:1000::",
            ),
            (
                "5f00::",
                "5f00:ffff:ffff:ffff:ffff:ffff:ffff:ffff",
                "5eff:ffff:ffff:ffff:ffff:ffff:ffff:ffff",
                "5f01::",
            ),
        ] {
            for address in [first, last] {
                assert!(
                    !public_origin_address(address.parse().unwrap()),
                    "{address}"
                );
            }
            for address in [before, after] {
                // Adjacent ORCHID prefixes remain denied by their own rule.
                let adjacent_orchid =
                    address.starts_with("2001:20:") || address.starts_with("2001:1f:");
                assert_eq!(
                    public_origin_address(address.parse().unwrap()),
                    !adjacent_orchid,
                    "{address}"
                );
            }
        }
    }

    #[test]
    fn t57_t58_transition_addresses_apply_ipv4_policy() {
        // ADR 0044 §2: public-origin checks include embedded IPv4 peers.
        for ipv4 in [
            "0.0.0.0",
            "10.0.0.1",
            "127.0.0.1",
            "169.254.169.254",
            "172.16.0.1",
            "192.168.1.1",
            "100.64.0.1",
            "198.18.0.1",
            "192.0.2.1",
            "224.0.0.1",
            "255.255.255.255",
            "8.8.8.8",
        ] {
            let ip: std::net::Ipv4Addr = ipv4.parse().unwrap();
            let expected = public_origin_address(IpAddr::V4(ip));
            let [a, b, c, d] = ip.octets();
            let high = u16::from_be_bytes([a, b]);
            let low = u16::from_be_bytes([c, d]);
            for address in [
                format!("64:ff9b::{high:x}:{low:x}"),
                format!("2002:{high:x}:{low:x}::"),
                format!("::{high:x}:{low:x}"),
                format!("::ffff:{high:x}:{low:x}"),
            ] {
                assert_eq!(
                    public_origin_address(address.parse().unwrap()),
                    expected,
                    "{address}"
                );
            }
        }
        for address in [
            "fec0::1",
            "feff:ffff::1",
            "100::1",
            "100:0:0:0:ffff::1",
            "2001::1",
            "2001:0:ffff::1",
        ] {
            assert!(
                !public_origin_address(address.parse().unwrap()),
                "{address}"
            );
        }
        assert!(public_origin_address(
            "2606:4700:4700::1111".parse().unwrap()
        ));
    }
}

fn mirror_allowed(parsed: &reqwest::Url, mirrors: &[String]) -> bool {
    let origin = parsed.origin().ascii_serialization();
    mirrors.iter().any(|allowed| allowed == &origin)
}

/// SPEC §15.3 / ADR 0044 §2: canonical transport text and explicit mirror policy.
/// This is lexical only; transports must also check every resolved peer address.
pub fn remote_origin_allowed(url: &str, host: &HostFacts) -> Result<String> {
    remote_origin_allowed_for_mirrors(url, &host.allowed_mirror_origins)
}

/// Transport equivalent of `remote_origin_allowed` without unrelated host facts.
pub fn remote_origin_allowed_for_mirrors(url: &str, mirrors: &[String]) -> Result<String> {
    https(url)?;
    let parsed = reqwest::Url::parse(url).expect("validated HTTPS origin");
    for allowed in mirrors {
        https(allowed)?;
        let mirror = reqwest::Url::parse(allowed).expect("validated mirror origin");
        if mirror.origin().ascii_serialization() != *allowed {
            return refuse("mirror policy must contain exact canonical HTTPS origins only");
        }
    }
    let name = parsed.host_str().expect("validated HTTPS host");
    let name = name.trim_end_matches('.').to_ascii_lowercase();
    let local_name = name == "localhost" || name.ends_with(".localhost");
    let address = name.trim_matches(['[', ']']).parse::<IpAddr>().ok();
    if !mirror_allowed(&parsed, mirrors)
        && (local_name || address.is_some_and(|ip| !public_origin_address(ip)))
    {
        return refuse("non-public origin requires explicit host mirror policy");
    }
    Ok(parsed.to_string())
}

/// Check the actual DNS result before connecting, not merely the URL's text.
/// Transports must pin checked addresses so DNS rebinding cannot bypass policy.
pub fn validate_origin_address(url: &str, address: IpAddr, host: &HostFacts) -> Result<()> {
    validate_origin_address_for_mirrors(url, address, &host.allowed_mirror_origins)
}

/// Apply the exact mirror policy to a resolved address before connecting.
pub fn validate_origin_address_for_mirrors(
    url: &str,
    address: IpAddr,
    mirrors: &[String],
) -> Result<()> {
    let canonical = remote_origin_allowed_for_mirrors(url, mirrors)?;
    let parsed = reqwest::Url::parse(&canonical).expect("validated HTTPS origin");
    if !public_origin_address(address) && !mirror_allowed(&parsed, mirrors) {
        return refuse("non-public resolved address requires explicit host mirror policy");
    }
    Ok(())
}
/// ADR 0044 / SPEC §15.3: isolated Git, without repository-driven effects.
/// The staging provider uses this prefix before its closed fetch/bundle argv.
pub fn secure_git_argv() -> Vec<String> {
    [
        "git",
        "-c",
        "core.hooksPath=/dev/null",
        "-c",
        "core.fsmonitor=false",
        "-c",
        "core.attributesFile=/dev/null",
        "-c",
        "core.autocrlf=false",
        "-c",
        "credential.helper=",
        "-c",
        "http.followRedirects=false",
        "-c",
        "protocol.allow=never",
        "-c",
        "protocol.https.allow=always",
        "-c",
        "transfer.fsckObjects=true",
        "-c",
        "fetch.fsckObjects=true",
        "-c",
        "submodule.recurse=false",
        "-c",
        "fetch.recurseSubmodules=false",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect()
}

/// Pure, unbound planning for read-only callers; not execution authorization.
/// SPEC §4.2: installation is neither registration nor deployment authority.
pub fn preview(verified: &VerifiedSpec, host: &HostFacts) -> Result<InstallPlan> {
    preview_inner(verified, host, None)
}

/// ADR 0044 §3 / SPEC §14: bind consent to the exact operation and destination.
pub fn preview_for_operation(
    verified: &VerifiedSpec,
    host: &HostFacts,
    operation: &str,
) -> Result<InstallPlan> {
    if !identifier(operation) {
        return refuse("operation must be a safe identifier of at most 128 characters");
    }
    preview_inner(verified, host, Some(operation))
}

fn preview_inner(
    verified: &VerifiedSpec,
    host: &HostFacts,
    operation: Option<&str>,
) -> Result<InstallPlan> {
    let spec = &verified.document;
    validate(spec)?;
    for url in spec
        .source
        .iter()
        .flat_map(|s| {
            std::iter::once(s.git.as_str()).chain(s.submodules.iter().map(|m| m.git.as_str()))
        })
        .chain(spec.package_indexes.iter().map(|i| i.url.as_str()))
        .chain(spec.archive.iter().map(|a| a.url.as_str()))
        .chain(
            spec.package
                .iter()
                .chain(&spec.build.packages)
                .filter_map(|p| p.artifact.as_ref().map(|a| a.url.as_str())),
        )
        .chain(
            verified
                .lock
                .iter()
                .flat_map(|l| l.artifacts.iter())
                .flat_map(|a| std::iter::once(a.url.as_str()).chain(a.origin.as_deref())),
        )
    {
        remote_origin_allowed(url, host)?;
    }
    if verified.patches.len() != spec.patches.len() {
        return refuse("verified patch set differs from document");
    }
    for (p, declared) in verified.patches.iter().zip(&spec.patches) {
        if p.declaration.path != declared.path
            || p.declaration.sha256 != declared.sha256
            || p.declaration.strip != declared.strip
            || hash(&p.bytes) != declared.sha256
            || patch_targets(&p.bytes, declared.strip)? != p.targets
        {
            return refuse("verified patch content differs from document");
        }
    }
    let spec_digest = hash(&serde_json::to_vec(spec).map_err(|e| InstallError(e.to_string()))?);
    if spec.platform != host.platform {
        return refuse("wrong platform for engine installation");
    }
    if !normal_absolute(&host.home)
        || host.home == Path::new("/")
        || !normal_absolute(&host.install_root)
        || !host.install_root.starts_with(&host.home)
        || host.install_root == host.home
    {
        return refuse(
            "install_root_unavailable: root must be a user-owned directory below the user's home",
        );
    }
    if let Some(p) = spec
        .python
        .as_ref()
        .filter(|_| spec.install.mode == Mode::Standard)
    {
        if !host.python.as_ref().is_some_and(|available| {
            available.version == p.version && normal_absolute(&available.executable)
        }) {
            return refuse("exact Python interpreter is not available in supplied host facts");
        }
    }
    if spec.install.mode == Mode::Strict {
        if !host.cgroup_available || !host.strict_sandbox_available {
            return refuse(
                "strict mode requires enforceable cgroup limits and an offline filesystem sandbox",
            );
        }
        validate_lock(
            spec,
            verified
                .lock
                .as_ref()
                .ok_or_else(|| InstallError("strict lock was not verified".into()))?,
        )?;
    }
    let requested = spec.build.limits.resolve()?;
    let policy = &host.policy;
    if policy.memory == 0
        || policy.cpus == 0
        || policy.timeout == 0
        || policy.disk == 0
        || policy.processes == 0
    {
        return refuse("host installation policy has an unusable resource ceiling");
    }
    let limits = Limits {
        memory: requested.memory.min(policy.memory),
        swap: requested.swap.min(policy.swap),
        cpus: requested.cpus.min(policy.cpus),
        timeout: requested.timeout.min(policy.timeout),
        disk: requested.disk.min(policy.disk),
        processes: requested.processes.min(policy.processes),
    };
    // Unbound previews cannot authorize execution; bound plans use the final
    // immutable destination before any venv is created (ADR 0044 §§3–4).
    let destination = host.install_root.join(operation.unwrap_or(&spec_digest));
    let source_dir = destination.join("source");
    let downloads_dir = destination.join("downloads");
    let mut env: BTreeMap<String, String> = BTreeMap::new();
    let mut tool_directories = if host.tool_directories.is_empty() {
        vec![PathBuf::from("/usr/bin"), PathBuf::from("/bin")]
    } else {
        host.tool_directories.clone()
    };
    if tool_directories.iter().any(|p| !valid_tool_path(p)) {
        return refuse(
            "tool directories must be normal absolute host paths without PATH separators",
        );
    }
    if spec.install.mode == Mode::Strict && tool_directories.iter().any(|p| !sandbox_tool_path(p)) {
        return refuse("strict tool directory is unreachable in the filesystem sandbox");
    }
    let mut source_git_path = None;
    if let Some(lock) = &verified.lock {
        let mut locked_directories: Vec<_> = lock
            .artifacts
            .iter()
            .filter(|a| a.role == ArtifactRole::BuildTool)
            .map(|a| {
                destination.join("tools").join(&a.id).join(
                    a.path
                        .as_ref()
                        .and_then(|p| Path::new(p).parent())
                        .unwrap_or(Path::new("bin")),
                )
            })
            .collect();
        if !locked_directories.is_empty() {
            // ADR 0044 §2: fetched tools cannot shadow the host Git measured
            // before any download or source staging at confirmed execution.
            source_git_path = Some(
                std::env::join_paths(&tool_directories)
                    .map_err(|_| InstallError("invalid tool directories".into()))?
                    .to_string_lossy()
                    .into_owned(),
            );
        }
        locked_directories.append(&mut tool_directories);
        tool_directories = locked_directories;
    }
    env.insert(
        "PATH".into(),
        std::env::join_paths(&tool_directories)
            .map_err(|_| InstallError("invalid tool directories".into()))?
            .to_string_lossy()
            .into_owned(),
    );
    let jobs = limits.cpus.min(2);
    for key in [
        BuildEnv::MaxJobs,
        BuildEnv::CmakeBuildParallelLevel,
        BuildEnv::CargoBuildJobs,
        BuildEnv::NinjaNumJobs,
        BuildEnv::OmpNumThreads,
        BuildEnv::NvccThreads,
    ] {
        let default = if key == BuildEnv::NvccThreads {
            1
        } else {
            jobs
        };
        let value = spec
            .build
            .env
            .get(&key)
            .and_then(|v| v.parse::<u32>().ok())
            .unwrap_or(default)
            .min(default);
        env.insert(key.name().into(), value.to_string());
    }
    if let Some(arch) = spec.build.env.get(&BuildEnv::TorchCudaArchList) {
        env.insert("TORCH_CUDA_ARCH_LIST".into(), arch.clone());
    }
    // The worker clears inherited env before applying this closed map. Cache
    // and JIT bounds persist into the receipt, not an executable shell profile.
    env.insert("PYTHONNOUSERSITE".into(), "1".into());
    env.insert("PYTHONDONTWRITEBYTECODE".into(), "1".into());
    env.insert("PIP_CONFIG_FILE".into(), "/dev/null".into());
    env.insert(
        "HOME".into(),
        destination.join("home").to_string_lossy().into_owned(),
    );
    env.insert("LANG".into(), "C.UTF-8".into());
    for (key, value) in [
        ("GIT_CONFIG_NOSYSTEM", "1"),
        ("GIT_CONFIG_SYSTEM", "/dev/null"),
        ("GIT_CONFIG_GLOBAL", "/dev/null"),
        ("GIT_CONFIG_COUNT", "0"),
        ("GIT_ATTR_NOSYSTEM", "1"),
        ("GIT_TERMINAL_PROMPT", "0"),
    ] {
        env.insert(key.into(), value.into());
    }
    for (key, suffix) in [
        ("XDG_CACHE_HOME", "cache"),
        ("CARGO_HOME", "cache/cargo"),
        ("CARGO_TARGET_DIR", "cache/cargo-target"),
        ("TORCH_EXTENSIONS_DIR", "cache/torch-extensions"),
        ("TRITON_CACHE_DIR", "cache/triton"),
        ("TMPDIR", "tmp"),
    ] {
        env.insert(
            key.into(),
            destination.join(suffix).to_string_lossy().into_owned(),
        );
    }
    let mut downloads = Vec::new();
    let add_download = |downloads: &mut Vec<Download>,
                        origin: String,
                        identity: String,
                        bytes,
                        expected_sha256: Option<String>,
                        name: &str| {
        downloads.push(Download {
            origin: reqwest::Url::parse(&origin)
                .expect("validated download origin")
                .to_string(),
            identity,
            bytes,
            hash_status: if expected_sha256.is_some() {
                "expected SHA-256"
            } else {
                "no hash available"
            }
            .into(),
            expected_sha256,
            destination: downloads_dir.join(name),
        });
    };
    if let Some(lock) = &verified.lock {
        for a in &lock.artifacts {
            add_download(
                &mut downloads,
                a.url.clone(),
                format!("{}=={}", a.name, a.version),
                Some(a.bytes),
                Some(a.sha256.clone()),
                &artifact_filename(a),
            );
        }
    } else {
        if let Some(s) = &spec.source {
            add_download(
                &mut downloads,
                s.git.clone(),
                s.commit.clone(),
                None,
                None,
                "source.bundle",
            );
            for (index, submodule) in s.submodules.iter().enumerate() {
                add_download(
                    &mut downloads,
                    submodule.git.clone(),
                    submodule.commit.clone(),
                    None,
                    None,
                    &format!("submodule-{index}.bundle"),
                );
            }
        }
        if let Some(a) = &spec.archive {
            add_download(
                &mut downloads,
                a.url.clone(),
                "native archive".into(),
                Some(a.bytes),
                a.sha256.clone(),
                "archive",
            );
        }
        for p in spec.package.iter().chain(&spec.build.packages) {
            let index = spec
                .package_indexes
                .iter()
                .find(|i| i.id == p.index)
                .expect("validated index");
            let (origin, bytes, digest) = p
                .artifact
                .as_ref()
                .map(|a| (a.url.clone(), Some(a.bytes), a.sha256.clone()))
                .unwrap_or((index.url.clone(), None, None));
            add_download(
                &mut downloads,
                origin,
                format!("{}=={} (index {})", p.name, p.version, p.index),
                bytes,
                digest,
                &package_filename(p),
            );
        }
    }
    let mut invocations = Vec::new();
    let mut report_counter = 0;
    let mut push = |mut argv: Vec<String>, cwd: &Path| {
        let is_git = argv.first().is_some_and(|a| a == "git");
        if is_git {
            let mut secured = secure_git_argv();
            secured.extend(argv.into_iter().skip(1));
            argv = secured;
        }
        if argv.get(2).is_some_and(|a| a == "pip") && argv.get(4).is_some_and(|a| a == "install") {
            report_counter += 1;
            argv.extend([
                "--disable-pip-version-check".into(),
                "--report".into(),
                destination
                    .join("reports")
                    .join(format!("{report_counter}.json"))
                    .to_string_lossy()
                    .into_owned(),
            ]);
        }
        let invocation_env = if let Some(path) = source_git_path.as_ref().filter(|_| is_git) {
            env.iter()
                .map(|(key, value)| {
                    (
                        key.clone(),
                        if key == "PATH" {
                            path.clone()
                        } else {
                            value.clone()
                        },
                    )
                })
                .collect()
        } else {
            env.clone()
        };
        invocations.push(Invocation {
            argv,
            cwd: cwd.to_owned(),
            env: invocation_env,
        });
    };
    let path = |p: &Path| p.to_string_lossy().into_owned();
    if let Some(s) = &spec.source {
        // Strict inputs are staged first and Git never contacts the network
        // from inside the worker. The source artifact is a verified Git bundle.
        push(
            vec![
                "git".into(),
                "init".into(),
                "--template=".into(),
                path(&source_dir),
            ],
            &destination,
        );
        let origin = if spec.install.mode == Mode::Strict {
            let a = verified
                .lock
                .as_ref()
                .expect("strict lock")
                .artifacts
                .iter()
                .find(|a| a.role == ArtifactRole::Source)
                .expect("covered source");
            path(&downloads_dir.join(artifact_filename(a)))
        } else {
            path(&downloads_dir.join("source.bundle"))
        };
        push(
            vec![
                "git".into(),
                "-c".into(),
                "protocol.file.allow=always".into(),
                "fetch".into(),
                "--no-tags".into(),
                "--no-recurse-submodules".into(),
                "--".into(),
                origin,
                s.commit.clone(),
            ],
            &source_dir,
        );
        push(
            vec![
                "git".into(),
                "-c".into(),
                "core.hooksPath=/dev/null".into(),
                "checkout".into(),
                "--detach".into(),
                s.commit.clone(),
                "--".into(),
            ],
            &source_dir,
        );
        // Explicit nested paths are source-root relative; initialize parents first.
        let mut submodules = s.submodules.iter().enumerate().collect::<Vec<_>>();
        submodules.sort_by(|(_, a), (_, b)| {
            a.path
                .split('/')
                .count()
                .cmp(&b.path.split('/').count())
                .then_with(|| a.path.cmp(&b.path))
        });
        for (index, submodule) in submodules {
            let directory = source_dir.join(&submodule.path);
            push(
                vec![
                    "git".into(),
                    "init".into(),
                    "--template=".into(),
                    path(&directory),
                ],
                &source_dir,
            );
            let bundle = if let Some(lock) = &verified.lock {
                let artifact = lock
                    .artifacts
                    .iter()
                    .find(|a| {
                        a.role == ArtifactRole::Submodule
                            && a.path.as_ref() == Some(&submodule.path)
                    })
                    .expect("covered submodule");
                downloads_dir.join(artifact_filename(artifact))
            } else {
                downloads_dir.join(format!("submodule-{index}.bundle"))
            };
            push(
                vec![
                    "git".into(),
                    "-c".into(),
                    "protocol.file.allow=always".into(),
                    "fetch".into(),
                    "--no-tags".into(),
                    "--no-recurse-submodules".into(),
                    "--".into(),
                    path(&bundle),
                    submodule.commit.clone(),
                ],
                &directory,
            );
            push(
                vec![
                    "git".into(),
                    "checkout".into(),
                    "--detach".into(),
                    submodule.commit.clone(),
                    "--".into(),
                ],
                &directory,
            );
        }
    }
    for p in &verified.patches {
        push(
            vec![
                "git".into(),
                "-c".into(),
                "core.hooksPath=/dev/null".into(),
                "apply".into(),
                "--whitespace=error".into(),
                format!("-p{}", p.declaration.strip),
                "--".into(),
                path(&destination.join("patches").join(&p.declaration.path)),
            ],
            &source_dir,
        );
    }
    match spec.build.backend {
        Backend::PythonWheel => {
            // Strict mode stages its hash-locked interpreter, rather than
            // trusting a same-version host executable with unknown bytes.
            let python = if spec.install.mode == Mode::Strict {
                destination.join("interpreter/bin/python")
            } else {
                host.python
                    .as_ref()
                    .expect("validated interpreter")
                    .executable
                    .clone()
            };
            let venv = destination.join("venv");
            let local_python = venv.join("bin/python");
            push(
                vec![
                    path(&python),
                    "-B".into(),
                    "-m".into(),
                    "venv".into(),
                    path(&venv),
                ],
                &destination,
            );
            // SPEC §15.3 / ADR 0044 §2: hashes alone do not establish the
            // declared distribution identity, even for a local wheel artifact.
            for package in spec.package.iter().chain(&spec.build.packages) {
                let wheel = if let Some(lock) = &verified.lock {
                    lock.artifacts
                        .iter()
                        .find(|a| {
                            matches!(
                                a.role,
                                ArtifactRole::BuildDependency | ArtifactRole::RuntimeDependency
                            ) && a.name == package.name
                                && a.version == package.version
                        })
                        .map(|a| downloads_dir.join(artifact_filename(a)))
                } else {
                    package
                        .artifact
                        .as_ref()
                        .map(|_| downloads_dir.join(package_filename(package)))
                };
                if let Some(wheel) = wheel.filter(|p| p.extension().is_some_and(|e| e == "whl")) {
                    push(
                        vec![
                            path(&local_python),
                            "-I".into(),
                            "-S".into(),
                            "-B".into(),
                            "-c".into(),
                            WHEEL_METADATA_INSPECTION.into(),
                            path(&wheel),
                            package.name.clone(),
                            package.version.clone(),
                        ],
                        &destination,
                    );
                }
            }
            let mut pip = vec![
                path(&local_python),
                "-m".into(),
                "pip".into(),
                "--isolated".into(),
                "install".into(),
            ];
            if spec.install.mode == Mode::Strict {
                pip.extend([
                    "--no-index".into(),
                    "--no-deps".into(),
                    "--find-links".into(),
                    path(&downloads_dir),
                ]);
            }
            if spec.install.only_binary {
                pip.push("--only-binary=:all:".into());
            }
            if let Some(lock) = &verified.lock {
                let mut args = pip.clone();
                args.extend(
                    lock.artifacts
                        .iter()
                        .filter(|a| {
                            matches!(
                                a.role,
                                ArtifactRole::BuildDependency | ArtifactRole::RuntimeDependency
                            )
                        })
                        .map(|a| path(&downloads_dir.join(artifact_filename(a)))),
                );
                if args.len() > pip.len() {
                    push(args, &destination);
                }
            } else {
                for package in &spec.build.packages {
                    let index = spec
                        .package_indexes
                        .iter()
                        .find(|i| i.id == package.index)
                        .expect("validated index");
                    let mut args = vec![
                        path(&local_python),
                        "-m".into(),
                        "pip".into(),
                        "--isolated".into(),
                        "install".into(),
                        "--index-url".into(),
                        reqwest::Url::parse(&index.url)
                            .expect("validated index")
                            .to_string(),
                    ];
                    if spec.install.only_binary {
                        args.push("--only-binary=:all:".into());
                    }
                    args.push(
                        package
                            .artifact
                            .as_ref()
                            .map(|_| path(&downloads_dir.join(package_filename(package))))
                            .unwrap_or_else(|| format!("{}=={}", package.name, package.version)),
                    );
                    push(args, &destination);
                }
            }
            if let Some(package) = &spec.package {
                if spec.install.mode == Mode::Standard {
                    let index = spec
                        .package_indexes
                        .iter()
                        .find(|i| i.id == package.index)
                        .expect("validated index");
                    let mut args = vec![
                        path(&local_python),
                        "-m".into(),
                        "pip".into(),
                        "--isolated".into(),
                        "install".into(),
                        "--index-url".into(),
                        reqwest::Url::parse(&index.url)
                            .expect("validated index")
                            .to_string(),
                    ];
                    if spec.install.only_binary {
                        args.push("--only-binary=:all:".into());
                    }
                    args.push(
                        package
                            .artifact
                            .as_ref()
                            .map(|_| path(&downloads_dir.join(package_filename(package))))
                            .unwrap_or_else(|| format!("{}=={}", package.name, package.version)),
                    );
                    push(args, &destination);
                }
            } else {
                let build_dir = spec
                    .source
                    .as_ref()
                    .and_then(|s| s.subdirectory.as_ref())
                    .map(|s| source_dir.join(s))
                    .unwrap_or_else(|| source_dir.clone());
                push(
                    vec![
                        path(&local_python),
                        "-m".into(),
                        "build".into(),
                        "--wheel".into(),
                        "--no-isolation".into(),
                        "--outdir".into(),
                        path(&destination.join("wheels")),
                        path(&build_dir),
                    ],
                    &source_dir,
                );
                let engine_package = match spec.engine {
                    Engine::Sglang => "sglang",
                    Engine::Vllm => "vllm",
                    Engine::Llamacpp => "llama-cpp-python",
                    Engine::Tensorfold => "tensorfold",
                    Engine::TensorrtLlm => "tensorrt-llm",
                };
                // The worker substitutes only the one validated wheel produced
                // by this build, never a remote distribution with the same name.
                let mut args = vec![
                    path(&local_python),
                    "-m".into(),
                    "pip".into(),
                    "--isolated".into(),
                    "install".into(),
                    "--find-links".into(),
                    path(&destination.join("wheels")),
                    format!("@built-wheel:{engine_package}"),
                ];
                if spec.install.mode == Mode::Strict {
                    args.extend(["--no-index".into(), "--no-deps".into()]);
                } else {
                    for (n, index) in spec.package_indexes.iter().enumerate() {
                        args.extend([
                            if n == 0 {
                                "--index-url"
                            } else {
                                "--extra-index-url"
                            }
                            .into(),
                            reqwest::Url::parse(&index.url)
                                .expect("validated index")
                                .to_string(),
                        ]);
                    }
                }
                if spec.install.only_binary {
                    args.push("--only-binary=:all:".into());
                }
                push(args, &destination);
            }
        }
        Backend::Cmake => {
            let options = spec.build.cmake.as_ref().expect("validated cmake");
            let cmake_source = spec
                .source
                .as_ref()
                .and_then(|s| s.subdirectory.as_ref())
                .map(|s| source_dir.join(s))
                .unwrap_or_else(|| source_dir.clone());
            let mut args = vec![
                "cmake".into(),
                "-S".into(),
                path(&cmake_source),
                "-B".into(),
                path(&destination.join("build")),
                format!("-DCMAKE_BUILD_TYPE={:?}", options.build_type),
                format!(
                    "-DCMAKE_INSTALL_PREFIX={}",
                    path(&destination.join("prefix"))
                ),
                format!("-DGGML_CUDA={}", if options.cuda { "ON" } else { "OFF" }),
            ];
            if !options.cuda_architectures.is_empty() {
                args.push(format!(
                    "-DCMAKE_CUDA_ARCHITECTURES={}",
                    options
                        .cuda_architectures
                        .iter()
                        .map(u16::to_string)
                        .collect::<Vec<_>>()
                        .join(";")
                ));
            }
            push(args, &destination);
            push(
                vec![
                    "cmake".into(),
                    "--build".into(),
                    path(&destination.join("build")),
                    "--parallel".into(),
                    jobs.to_string(),
                ],
                &destination,
            );
            push(
                vec![
                    "cmake".into(),
                    "--install".into(),
                    path(&destination.join("build")),
                ],
                &destination,
            );
        }
        Backend::NativeArchive => {} // S3 performs bounded, no-follow extraction, not a shell/tar command.
    }
    let mut warnings = vec!["Pins and hashes do not establish trust, reproducibility, qualification or readiness. Install, register-and-approve and deploy require separate confirmations.".into()];
    if spec.source.is_some() {
        warnings.push(
            "Git 2.37 or newer required for source fetches and checked when installation starts."
                .into(),
        );
    }
    if !host.cgroup_available {
        warnings.push("Bounded parallelism only: no enforced memory ceiling; the build may exhaust host memory.".into());
        warnings.push("Without cgroups, standard-mode processes can escape process-group tracking (for example via setsid); surviving escaped processes cannot be proven absent or safely reclaimed by the worker.".into());
    }
    if spec.install.mode == Mode::Standard {
        warnings.push("Standard mode runs upstream build code as the user with filesystem and network access; transitive/build-time downloads, sizes and hashes may be unknown until installation. Index-provided hashes must be checked; otherwise record an observed hash.".into());
        warnings.push("Standard mode upstream code can fetch from elsewhere and read the host user's files and CapyCTL role credentials.".into());
        warnings.push("Package indexes receive only prechecks; subsequent pip DNS, redirect and index-link traffic is not address-pinned.".into());
        if spec.source.is_some() && spec.package_indexes.len() > 1 {
            warnings.push("Source-wheel runtime dependencies may resolve across all declared indexes through --extra-index-url; index order is not a package-source priority guarantee.".into());
        }
    }
    let mut plan = InstallPlan {
        schema_version: 1,
        spec_digest,
        operation: operation.map(str::to_owned),
        lock_digest: spec.lock.as_ref().map(|l| l.sha256.clone()),
        host: host.clone(),
        mode: spec.install.mode,
        destination,
        downloads,
        invocations,
        spec: spec.clone(),
        patches: verified
            .patches
            .iter()
            .map(|p| PlannedPatch {
                path: p.declaration.path.clone(),
                sha256: p.declaration.sha256.clone(),
                strip: p.declaration.strip,
                targets: p.targets.clone(),
            })
            .collect(),
        limits,
        memory_enforcement: if host.cgroup_available {
            "cgroup_v2"
        } else {
            "bounded_parallelism_only"
        }
        .into(),
        network_during_build: spec.install.mode == Mode::Standard,
        dependency_resolution: if spec.install.mode == Mode::Standard {
            "install-time resolution; undeclared transitive and build downloads unknown"
        } else {
            "complete lock; offline; no re-resolution"
        }
        .into(),
        warnings,
        digest: String::new(),
    };
    let mut digest = Sha256::new();
    digest.update(b"capyctl.engine-install.plan.v1\0");
    digest.update(serde_json::to_vec(&plan).map_err(|e| InstallError(e.to_string()))?);
    plan.digest = hex::encode(digest.finalize());
    Ok(plan)
}
