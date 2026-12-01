//! ADR 0008 (owner decision 2026-09-23): engine installation identity and the
//! internals capyctl hooks, without hard-coded hashes or permission rules.
//!
//! **Fingerprint.** When the host registers its installations (agent start),
//! each is measured: the engine package's version from its `*.dist-info`
//! metadata, and a `sha256:` digest over a canonical manifest of the package's
//! files (relative path, size and SHA-256, sorted), in the style of the WE3
//! checkpoint manifest (`crate::checkpoint`). Bytecode caches (`__pycache__`,
//! `*.pyc`) are left out because the interpreter rewrites them on its own. The
//! walk is bounded and reads metadata and file bytes only; it never runs the
//! installation (ADR 0008 carve-out 2). A later launch measures again: a
//! different digest is drift, flagged in the host's status and in the
//! controller's event journal, and refused only when the installation's host
//! policy says `installation_drift: refuse` (default `warn`). An installation
//! that cannot be measured (a package outside the environment's
//! `site-packages`) is `unmeasured`, never a refusal here. #198 (ADR 0008
//! amendment 2026-10-30): [`unsupported_installation`] names an SGLang
//! installed in editable mode, which `engine add` and standalone's embedded
//! installation check refuse; an enrolled host never sends that code over the
//! protocol (ADR 0017 §2), and its launch fails at the engine's start.
//!
//! **Capabilities.** A launch that depends on a gated feature (today: deep
//! parking) runs `runtime/engine_capabilities.py` under the installation's own
//! interpreter (`-I -S`, bounded time and output) to probe by shape the
//! internals that feature needs. A capability reported missing refuses that
//! feature with a closed `capability_missing:<name>` reason; one that could not
//! be probed is unknown and refuses nothing here (the protected entry probes
//! again at startup). Nothing in this module inspects permission bits: engine
//! installation files get no permission rule.
//!
//! **Native TensorFold (ADR 0039 §2).** A native release root is measured
//! whole (every regular file under it: the binary, its CUDA kernels, its
//! libraries, `VERSION`, `SHA256SUMS`, the notices), so a replaced cubin is
//! drift. Registration also checks the publisher's `SHA256SUMS` when the
//! root holds one, and reads the binary's `capabilities --json` document in
//! place of the Python probe, which has nothing to import on that line.
//!
//! Passing fingerprints and probes are not qualification evidence (AGENTS.md).

use capyctl_config::custom::CustomManifest;
use capyctl_config::engine_policy::Engine;
use capyctl_config::tensorfold_native::{self, TensorfoldLine};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    io::Read,
    os::unix::{ffi::OsStrExt, fs::MetadataExt},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::Mutex,
    time::{Duration, Instant},
};

/// Domain separation for the canonical installation manifest.
pub const MANIFEST_DOMAIN: &[u8] = b"capyctl/installation-manifest/v1\n";
pub const DIGEST_PREFIX: &str = "sha256:";
/// Bounds on one installation package. Beyond them it is `unmeasured`.
pub const MAX_FILES: usize = 100_000;
pub const MAX_BYTES: u64 = 16 << 30;
const MAX_DEPTH: usize = 32;
const MAX_LIB_ENTRIES: usize = 256;
const MAX_SITE_ENTRIES: usize = 65_536;
const MAX_METADATA: u64 = 1 << 20;
const MAX_VERSION: usize = 128;
const CHUNK: usize = 1 << 20;
/// The capability probe imports the engine; it may take a while, never forever.
pub const PROBE_TIMEOUT: Duration = Duration::from_secs(120);
const MAX_PROBE_OUTPUT: usize = 64 << 10;
/// The probe helper in capyctl's runtime directory.
pub const PROBE_SCRIPT: &str = "engine_capabilities.py";
pub const PROBE_SCHEMA: &str = "capyctl/engine-capabilities/v1";

/// The closed capability names per engine (`runtime/engine_capabilities.py`).
pub fn capability_names(engine: Engine) -> &'static [&'static str] {
    match engine {
        Engine::Sglang => &["core", "deep_park", "metrics", "observation"],
        Engine::Vllm => &["core", "deep_park", "metrics"],
        Engine::Tensorfold => &["core", "deep_park", "metrics"],
        // ADR 0029 §2: nothing is probed; deep parking is reported missing.
        Engine::Llamacpp => &["deep_park"],
        // ADR 0038 §2: importing TensorRT-LLM starts MPI and CUDA, so it is
        // never probed; it is restart-only and deep parking is reported missing.
        Engine::TensorrtLlm => &["deep_park"],
        // ADR 0031 §1, §4: nothing is ever executed or probed; it cannot park.
        Engine::Custom => &["deep_park"],
    }
}

/// The installed Python package that is the engine; none for llama.cpp, a
/// bare binary (ADR 0029 §2). ADR 0038 §2: TensorRT-LLM's is its
/// distribution, `tensorrt_llm`.
pub fn package_name(engine: Engine) -> Option<&'static str> {
    match engine {
        Engine::Sglang => Some("sglang"),
        Engine::Vllm => Some("vllm"),
        Engine::Tensorfold => Some("tensorfold"),
        Engine::TensorrtLlm => Some(capyctl_config::tensorrt_llm::DISTRIBUTION),
        Engine::Llamacpp => None,
        // ADR 0031 §3: a custom engine is measured from its executable and
        // environment, never through a package of its own.
        Engine::Custom => None,
    }
}

/// Whether the capability probe (`runtime/engine_capabilities.py`, which
/// imports the engine) runs for `engine`. ADR 0029 §2, ADR 0031 §4: nothing is
/// probed for llama.cpp or a custom engine. ADR 0038 §2: nor for
/// TensorRT-LLM, whose import initializes MPI and CUDA.
fn probed(engine: Engine) -> bool {
    match engine {
        Engine::Sglang | Engine::Vllm | Engine::Tensorfold => true,
        Engine::Llamacpp | Engine::TensorrtLlm | Engine::Custom => false,
    }
}

/// ADR 0008: the import packages one installation's digest covers, under
/// its `site-packages`: the engine package alone, or, ADR 0038 §2, every
/// import package of TensorRT-LLM's distribution (`tensorrt_llm/` and
/// `triton_kernels/`; the wheel's top-level `examples/` is never imported by
/// the server and is left out).
fn import_packages(engine: Engine) -> &'static [&'static str] {
    match engine {
        Engine::Sglang => &["sglang"],
        Engine::Vllm => &["vllm"],
        Engine::Tensorfold => &["tensorfold"],
        Engine::TensorrtLlm => capyctl_config::tensorrt_llm::IMPORT_PACKAGES,
        Engine::Llamacpp | Engine::Custom => &[],
    }
}

/// A closed failure category; never a path, a file name or OS text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum FingerprintError {
    /// No `site-packages/<engine>` beside the installation's interpreter.
    #[error("not_found")]
    NotFound,
    /// More than one Python library directory holds the package.
    #[error("ambiguous")]
    Ambiguous,
    #[error("too_large")]
    TooLarge,
    /// A special file (not a regular file, directory or symbolic link).
    #[error("unsafe_file")]
    UnsafeFile,
    /// A file changed while it was being measured.
    #[error("changed")]
    Changed,
    #[error("io_error")]
    Io,
}

/// One installation's measured identity.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct InstallationFingerprint {
    /// The package's own version (`Version:` in its dist-info), or `unknown`.
    pub version: String,
    /// `sha256:<64 hex>` over the canonical manifest.
    pub digest: String,
    pub files: usize,
    pub bytes: u64,
}

/// The interpreter an installation runs capyctl's entries with: the executable
/// itself when it is a Python interpreter, else the `python3` beside it.
pub fn interpreter(executable: &Path) -> Option<PathBuf> {
    capyctl_adapters::vllm::interpreter_for(executable.to_str()?)
        .ok()
        .map(PathBuf::from)
}

/// `<prefix>/lib/python3.N/site-packages` holding the engine package, where
/// `<prefix>` is the interpreter's environment (never resolved through links,
/// so a virtual environment keeps its own tree). Exactly one must hold it.
pub fn site_packages(engine: Engine, executable: &Path) -> Result<PathBuf, FingerprintError> {
    let package = package_name(engine).ok_or(FingerprintError::NotFound)?;
    site_packages_holding(package, executable)
}

/// As [`site_packages`], for any top-level package of the environment
/// (ADR 0033 §1: LMCache in the engine's own environment).
pub fn site_packages_holding(
    package: &str,
    executable: &Path,
) -> Result<PathBuf, FingerprintError> {
    let interpreter = interpreter(executable).ok_or(FingerprintError::NotFound)?;
    let prefix = interpreter
        .parent()
        .and_then(Path::parent)
        .ok_or(FingerprintError::NotFound)?;
    let lib = prefix.join("lib");
    let entries = std::fs::read_dir(&lib).map_err(|_| FingerprintError::NotFound)?;
    let mut found = Vec::new();
    for (index, entry) in entries.enumerate() {
        if index >= MAX_LIB_ENTRIES {
            return Err(FingerprintError::TooLarge);
        }
        let entry = entry.map_err(|_| FingerprintError::Io)?;
        let name = entry.file_name();
        if !name.as_bytes().starts_with(b"python3.") {
            continue;
        }
        let site = lib.join(&name).join("site-packages");
        if std::fs::symlink_metadata(site.join(package)).is_ok_and(|metadata| metadata.is_dir()) {
            found.push(site);
        }
    }
    match found.len() {
        0 => Err(FingerprintError::NotFound),
        1 => Ok(found.remove(0)),
        _ => Err(FingerprintError::Ambiguous),
    }
}

/// #198 / #235: the closed refusal of an editable SGLang. Engine add and
/// standalone refuse it directly; an enrolled host reports it only toward
/// a server advertising `installation_unsupported` (ADR 0017).
pub const EDITABLE_REFUSAL: &str = "installation_unsupported:editable";

/// #198, ADR 0008 amendment 2026-10-30: the closed refusal of an installation
/// the engine's protected entry can never import, else `None`. SGLang's entry
/// runs under `python -I -S` and puts only the environment's `site-packages`
/// on its path (SPEC §9.2); it never runs a `.pth` file. An editable SGLang
/// (`pip install -e`, the lmsysorg/sglang image's layout) leaves no package
/// there, only a `.pth` hook pointing at a source checkout outside the
/// environment, which the registered fingerprint and drift flag do not
/// cover, so it is refused rather than added to the path. A package directory
/// in `site-packages` is never refused, whatever else lies beside it, nor is
/// a link to one: the entry imports it through the link (measurement still
/// calls it `unmeasured`, since it never follows links). Reads directory
/// entries and at most one small `direct_url.json`; nothing runs.
pub fn unsupported_installation(engine: Engine, executable: &Path) -> Option<&'static str> {
    if engine != Engine::Sglang {
        return None;
    }
    let package = package_name(engine)?;
    let prefix = interpreter(executable)?.parent()?.parent()?.to_path_buf();
    let sites: Vec<PathBuf> = std::fs::read_dir(prefix.join("lib"))
        .ok()?
        .flatten()
        .take(MAX_LIB_ENTRIES)
        .filter(|entry| entry.file_name().as_bytes().starts_with(b"python3."))
        .map(|entry| entry.path().join("site-packages"))
        .collect();
    if sites
        .iter()
        .any(|site| std::fs::metadata(site.join(package)).is_ok_and(|m| m.is_dir()))
    {
        return None;
    }
    sites
        .iter()
        .any(|site| editable_in(site, package))
        .then_some(EDITABLE_REFUSAL)
}

/// Whether `site` records `package` as an editable install: setuptools'
/// `__editable__.<package>-<version>.pth` or its
/// `__editable___<package>_<version>_finder.py` (PEP 660; the version starts
/// with a digit, so another distribution's, such as sgl-router's
/// `__editable___sglang_router_<version>_finder.py`, is not this one), a
/// legacy `<package>.egg-link`, or the package's own `direct_url.json`
/// saying `"dir_info": {"editable": true}` (PEP 610, written by pip for any
/// build backend).
fn editable_in(site: &Path, package: &str) -> bool {
    let Ok(entries) = std::fs::read_dir(site) else {
        return false;
    };
    let (pth, finder, link) = (
        format!("__editable__.{package}-"),
        format!("__editable___{package}_"),
        format!("{package}.egg-link"),
    );
    let versioned = |name: &str, prefix: &str, suffix: &str| {
        name.strip_prefix(prefix)
            .is_some_and(|rest| rest.starts_with(|c: char| c.is_ascii_digit()))
            && name.ends_with(suffix)
    };
    for entry in entries.flatten().take(MAX_SITE_ENTRIES) {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if versioned(&name, &pth, ".pth") || versioned(&name, &finder, "_finder.py") || name == link
        {
            return true;
        }
    }
    dist_info(site, package).is_some_and(|dist| {
        let mut text = Vec::new();
        std::fs::File::open(dist.join("direct_url.json"))
            .and_then(|file| file.take(MAX_METADATA).read_to_end(&mut text))
            .ok()
            .and_then(|_| serde_json::from_slice::<serde_json::Value>(&text).ok())
            .is_some_and(|url| url["dir_info"]["editable"] == true)
    })
}

/// The package version from exactly one `<package>-<version>.dist-info`.
fn version(site: &Path, package: &str) -> String {
    dist_info_version(site, package).unwrap_or_else(|| "unknown".to_owned())
}

/// The `Version:` of exactly one `<package>-<version>.dist-info` in `site`,
/// read within bounds; `None` when there is none, more than one, or no
/// valid version.
pub(crate) fn dist_info_version(site: &Path, package: &str) -> Option<String> {
    let dist = dist_info(site, package)?;
    let mut text = String::new();
    std::fs::File::open(dist.join("METADATA"))
        .and_then(|file| file.take(MAX_METADATA).read_to_string(&mut text))
        .ok()?;
    text.lines()
        .find_map(|line| line.strip_prefix("Version: "))
        .map(str::trim)
        .filter(|value| {
            !value.is_empty()
                && value.len() <= MAX_VERSION
                && value.bytes().all(|b| b.is_ascii_graphic())
        })
        .map(str::to_owned)
}

/// Exactly one `<package>-<version>.dist-info` directory in `site`.
pub(crate) fn dist_info(site: &Path, package: &str) -> Option<PathBuf> {
    let entries = std::fs::read_dir(site).ok()?;
    let prefix = format!("{package}-");
    let mut matches = Vec::new();
    for (index, entry) in entries.enumerate() {
        if index >= MAX_SITE_ENTRIES {
            return None;
        }
        let entry = entry.ok()?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with(&prefix) && name.ends_with(".dist-info") {
            matches.push(entry.path());
        }
    }
    let [dist] = <[PathBuf; 1]>::try_from(matches).ok()?;
    Some(dist)
}

/// One file's stat identity; any difference forces a rehash.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Identity {
    device: u64,
    inode: u64,
    size: u64,
    mtime: (i64, i64),
    ctime: (i64, i64),
}

impl Identity {
    fn of(metadata: &std::fs::Metadata) -> Self {
        Self {
            device: metadata.dev(),
            inode: metadata.ino(),
            size: metadata.size(),
            mtime: (metadata.mtime(), metadata.mtime_nsec()),
            ctime: (metadata.ctime(), metadata.ctime_nsec()),
        }
    }
}

/// Measures installations, keeping each file's hash under its stat identity so
/// a launch re-measures an unchanged installation without reading it again.
#[derive(Default)]
pub struct InstallationMeasurer {
    cache: Mutex<BTreeMap<PathBuf, (Identity, [u8; 32])>>,
}

impl InstallationMeasurer {
    pub fn new() -> Self {
        Self::default()
    }

    /// Measure one installation of `engine` started through `executable`. A
    /// custom engine measured here has no manifest: its default root (ADR
    /// 0031 §3); [`Self::measure_profile`] takes the manifest. Every engine
    /// but TensorFold has one line; a TensorFold installation measured here
    /// is the Python line's (ADR 0039 §1).
    pub fn measure(
        &self,
        engine: Engine,
        executable: &Path,
    ) -> Result<InstallationFingerprint, FingerprintError> {
        self.measure_profile(engine, TensorfoldLine::Python, executable, None)
    }

    /// As [`Self::measure`], on `line` (ADR 0039 §1: a native TensorFold
    /// release is measured from its root, [`Self::measure_native`]) and with
    /// a custom engine's manifest (ADR 0031 §3: its `environment` replaces
    /// the default root, its `version` is the fingerprint's). `line` matters
    /// for TensorFold only, `custom` for a custom engine only.
    pub fn measure_profile(
        &self,
        engine: Engine,
        line: TensorfoldLine,
        executable: &Path,
        custom: Option<&CustomManifest>,
    ) -> Result<InstallationFingerprint, FingerprintError> {
        if engine == Engine::Custom {
            return self.measure_custom(executable, custom);
        }
        if engine == Engine::Tensorfold && line.is_native() {
            return self.measure_native(executable);
        }
        let Some(package) = package_name(engine) else {
            return self.measure_binary(executable);
        };
        let site = site_packages(engine, executable)?;
        let (digest, files, bytes) = match import_packages(engine) {
            [_] => self.measure_tree(&site.join(package))?,
            packages => self.measure_packages(&site, packages)?,
        };
        Ok(InstallationFingerprint {
            version: version(&site, package),
            digest,
            files,
            bytes,
        })
    }

    /// ADR 0039 §2, ADR 0008: a native TensorFold installation is its release
    /// root, the directory above `bin/tensorfold-native`, measured whole by
    /// [`Self::measure_tree`]'s walk and bounds: the kernel set is loaded
    /// code, so a digest of the binary alone would miss a replaced cubin. The
    /// version is the root's `VERSION` file, else `unknown`.
    fn measure_native(
        &self,
        executable: &Path,
    ) -> Result<InstallationFingerprint, FingerprintError> {
        let metadata =
            std::fs::symlink_metadata(executable).map_err(|_| FingerprintError::NotFound)?;
        if !metadata.is_file() {
            return Err(FingerprintError::UnsafeFile);
        }
        let root = native_root(executable).ok_or(FingerprintError::NotFound)?;
        let (digest, files, bytes) = self.measure_tree(root)?;
        Ok(InstallationFingerprint {
            version: match crate::engines::release_version(root) {
                crate::engines::ReleaseVersion::Stated(version) => version,
                _ => "unknown".to_owned(),
            },
            digest,
            files,
            bytes,
        })
    }

    /// ADR 0008: the `sha256:` digest of the canonical manifest over every
    /// file under `root` (bytecode caches left out), with its file and byte
    /// counts, within the installation bounds.
    pub(crate) fn measure_tree(
        &self,
        root: &Path,
    ) -> Result<(String, usize, u64), FingerprintError> {
        let mut collected = Collected::default();
        self.walk(root, b"", &mut collected)?;
        // Forget files that left the installation, so the cache stays bounded.
        if let Ok(mut cache) = self.cache.lock() {
            cache.retain(|path, _| !path.starts_with(root) || collected.seen.contains(path));
        }
        let digest = manifest_digest(&mut collected.entries)?;
        Ok((digest, collected.entries.len(), collected.total))
    }

    /// ADR 0008, ADR 0038 §2: one canonical manifest over several import
    /// packages of `site`, each file named `<package>/<relative path>`
    /// (bytecode caches left out, a link by its target text), within the
    /// installation bounds. A package that is absent contributes nothing (its
    /// absence changes the digest); one that is not a directory is refused.
    fn measure_packages(
        &self,
        site: &Path,
        packages: &[&str],
    ) -> Result<(String, usize, u64), FingerprintError> {
        let mut collected = Collected::default();
        let mut roots = Vec::new();
        for package in packages {
            let root = site.join(package);
            match std::fs::symlink_metadata(&root) {
                Ok(metadata) if metadata.is_dir() => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Ok(_) => return Err(FingerprintError::UnsafeFile),
                Err(_) => return Err(FingerprintError::Io),
            }
            self.walk(&root, package.as_bytes(), &mut collected)?;
            roots.push(root);
        }
        if let Ok(mut cache) = self.cache.lock() {
            cache.retain(|path, _| {
                !roots.iter().any(|root| path.starts_with(root)) || collected.seen.contains(path)
            });
        }
        let digest = manifest_digest(&mut collected.entries)?;
        Ok((digest, collected.entries.len(), collected.total))
    }

    /// ADR 0008: every file under `root` (bytecode caches left out, a link by
    /// its target text), named `prefix/<relative path>` (no prefix when
    /// `prefix` is empty), within the installation bounds.
    fn walk(
        &self,
        root: &Path,
        prefix: &[u8],
        into: &mut Collected,
    ) -> Result<(), FingerprintError> {
        let mut stack: Vec<(PathBuf, Vec<u8>, usize)> =
            vec![(root.to_path_buf(), prefix.to_vec(), 0)];
        while let Some((dir, relative, depth)) = stack.pop() {
            if depth > MAX_DEPTH {
                return Err(FingerprintError::TooLarge);
            }
            let listing = std::fs::read_dir(&dir).map_err(|_| FingerprintError::Io)?;
            for entry in listing {
                let entry = entry.map_err(|_| FingerprintError::Io)?;
                let name = entry.file_name();
                let name = name.as_bytes();
                let mut path_bytes = relative.clone();
                if !path_bytes.is_empty() {
                    path_bytes.push(b'/');
                }
                path_bytes.extend_from_slice(name);
                let path = entry.path();
                let metadata =
                    std::fs::symlink_metadata(&path).map_err(|_| FingerprintError::Changed)?;
                let kind = metadata.file_type();
                if kind.is_dir() {
                    if name == b"__pycache__" {
                        continue;
                    }
                    stack.push((path, path_bytes, depth + 1));
                    continue;
                }
                if name.ends_with(b".pyc") {
                    continue;
                }
                if into.entries.len() >= MAX_FILES {
                    return Err(FingerprintError::TooLarge);
                }
                let (size, digest) = if kind.is_symlink() {
                    link_digest(&path)?
                } else if kind.is_file() {
                    (metadata.size(), self.hash(&path, &metadata)?)
                } else {
                    return Err(FingerprintError::UnsafeFile);
                };
                into.push(path_bytes, path, size, digest)?;
            }
        }
        Ok(())
    }

    /// ADR 0031 §3: a custom engine's installation is its executable, the
    /// interpreter its virtual environment's `bin/python3` runs (followed to
    /// its file, which may be outside the tree), and its root: the
    /// manifest's `environment`, else the whole virtual environment the
    /// executable is in, else nothing more. Named `executable`,
    /// `interpreter` and `root/<relative path>` in the canonical manifest.
    /// Nothing is executed. The version is the manifest's, else
    /// `unversioned`.
    fn measure_custom(
        &self,
        executable: &Path,
        custom: Option<&CustomManifest>,
    ) -> Result<InstallationFingerprint, FingerprintError> {
        let metadata =
            std::fs::symlink_metadata(executable).map_err(|_| FingerprintError::NotFound)?;
        if !metadata.is_file() {
            return Err(FingerprintError::UnsafeFile);
        }
        let layout = custom_installation(executable, custom);
        let mut collected = Collected::default();
        collected.push(
            b"executable".to_vec(),
            executable.to_path_buf(),
            metadata.size(),
            self.hash(executable, &metadata)?,
        )?;
        if let Some(interpreter) = &layout.interpreter {
            let metadata =
                std::fs::symlink_metadata(interpreter).map_err(|_| FingerprintError::Changed)?;
            if !metadata.is_file() {
                return Err(FingerprintError::UnsafeFile);
            }
            collected.push(
                b"interpreter".to_vec(),
                interpreter.clone(),
                metadata.size(),
                self.hash(interpreter, &metadata)?,
            )?;
        }
        if let Some(root) = &layout.root {
            self.walk(root, b"root", &mut collected)?;
        }
        if let Ok(mut cache) = self.cache.lock() {
            cache.retain(|path, _| {
                layout
                    .root
                    .as_ref()
                    .is_none_or(|root| !path.starts_with(root))
                    || collected.seen.contains(path)
            });
        }
        let digest = manifest_digest(&mut collected.entries)?;
        Ok(InstallationFingerprint {
            version: custom.map_or_else(
                || capyctl_config::custom::UNVERSIONED.to_owned(),
                CustomManifest::build_fingerprint,
            ),
            digest,
            files: collected.entries.len(),
            bytes: collected.total,
        })
    }

    /// ADR 0029 §2, ADR 0008: a bare-binary installation (llama.cpp's
    /// `llama-server`) is the binary and every `lib*.so*` entry in its
    /// directory and, for the CMake install layout `<prefix>/bin/<binary>`,
    /// in `<prefix>/lib`: llama.cpp's own libraries, the backends a
    /// `GGML_BACKEND_DL` build loads, and runtime libraries unpacked beside a
    /// prebuilt binary. A link counts by its target text, as in a package
    /// tree. The version is the one a `libllama.so.X.Y.Z` name gives, else
    /// `unknown`; the build `--version` reports is the profile's fingerprint.
    fn measure_binary(
        &self,
        executable: &Path,
    ) -> Result<InstallationFingerprint, FingerprintError> {
        let metadata =
            std::fs::symlink_metadata(executable).map_err(|_| FingerprintError::NotFound)?;
        if !metadata.is_file() {
            return Err(FingerprintError::UnsafeFile);
        }
        let dir = executable.parent().ok_or(FingerprintError::NotFound)?;
        let name = executable.file_name().ok_or(FingerprintError::NotFound)?;
        let mut dirs: Vec<(&[u8], PathBuf)> = vec![(b"", dir.to_path_buf())];
        if let Some(lib) = install_layout_lib(dir) {
            dirs = vec![(b"bin/", dir.to_path_buf()), (b"lib/", lib)];
        }
        let mut entries = vec![(
            [dirs[0].0, name.as_bytes()].concat(),
            metadata.size(),
            self.hash(executable, &metadata)?,
        )];
        let mut total = metadata.size();
        let mut seen = std::collections::BTreeSet::from([executable.to_path_buf()]);
        for (prefix, dir) in &dirs {
            let listing = std::fs::read_dir(dir).map_err(|_| FingerprintError::Io)?;
            for entry in listing {
                let entry = entry.map_err(|_| FingerprintError::Io)?;
                let file = entry.file_name();
                if !shared_library(file.as_bytes()) {
                    continue;
                }
                let path = entry.path();
                let metadata =
                    std::fs::symlink_metadata(&path).map_err(|_| FingerprintError::Changed)?;
                let kind = metadata.file_type();
                if kind.is_dir() {
                    continue;
                }
                if entries.len() >= MAX_FILES {
                    return Err(FingerprintError::TooLarge);
                }
                let (size, digest) = if kind.is_symlink() {
                    link_digest(&path)?
                } else if kind.is_file() {
                    (metadata.size(), self.hash(&path, &metadata)?)
                } else {
                    return Err(FingerprintError::UnsafeFile);
                };
                total = total.checked_add(size).ok_or(FingerprintError::TooLarge)?;
                if total > MAX_BYTES {
                    return Err(FingerprintError::TooLarge);
                }
                seen.insert(path);
                entries.push(([*prefix, file.as_bytes()].concat(), size, digest));
            }
        }
        if let Ok(mut cache) = self.cache.lock() {
            cache.retain(|path, _| {
                !dirs
                    .iter()
                    .any(|(_, dir)| path.parent() == Some(dir.as_path()))
                    || seen.contains(path)
            });
        }
        let digest = manifest_digest(&mut entries)?;
        let lib_dirs: Vec<&Path> = dirs.iter().map(|(_, dir)| dir.as_path()).collect();
        Ok(InstallationFingerprint {
            version: library_version(&lib_dirs).unwrap_or_else(|| "unknown".into()),
            digest,
            files: entries.len(),
            bytes: total,
        })
    }

    fn hash(&self, path: &Path, before: &std::fs::Metadata) -> Result<[u8; 32], FingerprintError> {
        let identity = Identity::of(before);
        if let Some((cached, digest)) = self.cache.lock().ok().and_then(|c| c.get(path).copied()) {
            if cached == identity {
                return Ok(digest);
            }
        }
        let mut file = std::fs::File::open(path).map_err(|_| FingerprintError::Changed)?;
        let mut hasher = Sha256::new();
        let mut buffer = vec![0u8; CHUNK];
        let mut read: u64 = 0;
        loop {
            let n = file.read(&mut buffer).map_err(|_| FingerprintError::Io)?;
            if n == 0 {
                break;
            }
            read += n as u64;
            hasher.update(&buffer[..n]);
        }
        let after = file.metadata().map_err(|_| FingerprintError::Io)?;
        if read != identity.size || Identity::of(&after) != identity {
            return Err(FingerprintError::Changed);
        }
        let digest: [u8; 32] = hasher.finalize().into();
        if let Ok(mut cache) = self.cache.lock() {
            cache.insert(path.to_owned(), (identity, digest));
        }
        Ok(digest)
    }
}

/// ADR 0008: the canonical manifest over `entries` (relative path, size and
/// SHA-256), sorted by path.
fn manifest_digest(entries: &mut [(Vec<u8>, u64, [u8; 32])]) -> Result<String, FingerprintError> {
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    let mut manifest = Sha256::new();
    manifest.update(MANIFEST_DOMAIN);
    for (path, size, digest) in entries.iter() {
        if path.iter().any(|&b| b == b'\n' || b == 0) {
            return Err(FingerprintError::UnsafeFile);
        }
        manifest.update(path);
        manifest.update([0]);
        manifest.update(size.to_string().as_bytes());
        manifest.update([0]);
        manifest.update(hex::encode(digest).as_bytes());
        manifest.update(b"\n");
    }
    Ok(format!(
        "{DIGEST_PREFIX}{}",
        hex::encode(manifest.finalize())
    ))
}

/// The canonical manifest's entries as a measurement collects them, within
/// the installation bounds (ADR 0008).
#[derive(Default)]
struct Collected {
    entries: Vec<(Vec<u8>, u64, [u8; 32])>,
    total: u64,
    /// The files measured, so the cache forgets the ones that left.
    seen: std::collections::BTreeSet<PathBuf>,
}

impl Collected {
    fn push(
        &mut self,
        name: Vec<u8>,
        path: PathBuf,
        size: u64,
        digest: [u8; 32],
    ) -> Result<(), FingerprintError> {
        if self.entries.len() >= MAX_FILES {
            return Err(FingerprintError::TooLarge);
        }
        self.total = self
            .total
            .checked_add(size)
            .ok_or(FingerprintError::TooLarge)?;
        if self.total > MAX_BYTES {
            return Err(FingerprintError::TooLarge);
        }
        self.seen.insert(path);
        self.entries.push((name, size, digest));
        Ok(())
    }
}

/// ADR 0031 §3: what a custom engine's installation covers besides its
/// executable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CustomInstallation {
    /// The tree measured: the manifest's `environment`, else the virtual
    /// environment the executable is in, else none (the executable alone).
    pub root: Option<PathBuf>,
    /// Whether `root` is the manifest's `environment`.
    pub declared_root: bool,
    /// The file the virtual environment's `bin/python3` runs, followed
    /// through its links (usually outside the tree). Kept when the manifest
    /// names another root.
    pub interpreter: Option<PathBuf>,
}

/// ADR 0031 §3: the virtual environment `executable` is in: its directory is
/// `bin` and the directory above holds `pyvenv.cfg`. Lexical, as ADR 0018 §1.
pub fn virtual_environment(executable: &Path) -> Option<PathBuf> {
    let bin = executable
        .parent()
        .filter(|dir| dir.file_name().is_some_and(|name| name == "bin"))?;
    let prefix = bin.parent()?;
    std::fs::symlink_metadata(prefix.join("pyvenv.cfg"))
        .is_ok_and(|metadata| metadata.is_file())
        .then(|| prefix.to_path_buf())
}

/// ADR 0031 §3: the root and interpreter a custom engine's measurement
/// covers, read from directory metadata only.
pub fn custom_installation(
    executable: &Path,
    custom: Option<&CustomManifest>,
) -> CustomInstallation {
    let venv = virtual_environment(executable);
    let interpreter = venv
        .as_ref()
        .and_then(|venv| std::fs::canonicalize(venv.join("bin/python3")).ok());
    let declared = custom.and_then(|manifest| manifest.environment.as_deref());
    CustomInstallation {
        root: declared.map(PathBuf::from).or(venv),
        declared_root: declared.is_some(),
        interpreter,
    }
}

/// A symbolic link's own target text, never what it points at.
fn link_digest(path: &Path) -> Result<(u64, [u8; 32]), FingerprintError> {
    let target = std::fs::read_link(path).map_err(|_| FingerprintError::Changed)?;
    let mut hasher = Sha256::new();
    hasher.update(b"symlink:");
    hasher.update(target.as_os_str().as_bytes());
    Ok((target.as_os_str().len() as u64, hasher.finalize().into()))
}

/// ADR 0029 §2: `lib*.so` or `lib*.so.*`.
fn shared_library(name: &[u8]) -> bool {
    name.starts_with(b"lib")
        && name
            .windows(3)
            .enumerate()
            .any(|(at, window)| window == b".so" && matches!(name.get(at + 3), None | Some(b'.')))
}

/// ADR 0029 §2: `<prefix>/lib` when `bin` is `<prefix>/bin` and that
/// directory exists (not a link), the CMake install layout.
pub(crate) fn install_layout_lib(bin: &Path) -> Option<PathBuf> {
    let lib = bin
        .file_name()
        .filter(|name| *name == "bin")
        .and(bin.parent())?
        .join("lib");
    std::fs::symlink_metadata(&lib)
        .is_ok_and(|metadata| metadata.is_dir())
        .then_some(lib)
}

/// ADR 0029 §2: the version a `libllama.so.<major>.<minor>.<patch>` name in
/// `dirs` gives, read from directory entries only. `None` when there is no
/// such name, or names disagree.
pub fn library_version(dirs: &[&Path]) -> Option<String> {
    let mut found: Option<String> = None;
    for dir in dirs {
        let Ok(entries) = std::fs::read_dir(dir) else {
            continue;
        };
        for entry in entries.flatten().take(MAX_SITE_ENTRIES) {
            let name = entry.file_name();
            let Some(version) = name.to_str().and_then(|n| n.strip_prefix("libllama.so.")) else {
                continue;
            };
            let parts: Vec<&str> = version.split('.').collect();
            if parts.len() != 3
                || version.len() > MAX_VERSION
                || parts
                    .iter()
                    .any(|p| p.is_empty() || !p.bytes().all(|b| b.is_ascii_digit()))
            {
                continue;
            }
            match &found {
                Some(seen) if seen != version => return None,
                _ => found = Some(version.to_owned()),
            }
        }
    }
    found
}

/// ADR 0039 §2: the release root of a native TensorFold executable, the
/// directory above its `bin` (lexical, as resolution names it).
pub fn native_root(executable: &Path) -> Option<&Path> {
    executable
        .parent()
        .filter(|bin| bin.file_name().is_some_and(|name| name == "bin"))?
        .parent()
}

/// ADR 0039 §2, §12: what a native TensorFold installation reports for the
/// capabilities a launch may depend on, without running anything: it has no
/// park path, so `deep_park` is missing.
pub fn native_capability_report() -> CapabilityReport {
    CapabilityReport {
        missing: BTreeMap::from([("deep_park".to_owned(), vec!["unsupported".to_owned()])]),
    }
}

/// ADR 0039 §2, §16: why `engine add` refuses a native TensorFold release it
/// cannot drive: a changed archive (`SHA256SUMS`) or a capabilities document
/// without what CapyCTL renders. Always `engine_unsupported`; never a
/// refusal for the version being uncertified.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeReleaseError(pub String);

impl NativeReleaseError {
    pub fn code(&self) -> &'static str {
        "engine_unsupported"
    }
}

impl std::fmt::Display for NativeReleaseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// The SHA-256 of one regular file, counted into `total` within the
/// installation bounds (ADR 0008).
fn file_sha256(path: &Path, total: &mut u64) -> Result<[u8; 32], NativeReleaseError> {
    let unreadable = || NativeReleaseError(format!("{} cannot be read", path.display()));
    let mut file = std::fs::File::open(path).map_err(|_| unreadable())?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; CHUNK];
    loop {
        let n = file.read(&mut buffer).map_err(|_| unreadable())?;
        if n == 0 {
            break;
        }
        *total = total.saturating_add(n as u64);
        if *total > MAX_BYTES {
            return Err(NativeReleaseError(format!(
                "the files {} lists exceed {MAX_BYTES} bytes, more than an installation may \
                 hold",
                tensorfold_native::CHECKSUMS_FILE
            )));
        }
        hasher.update(&buffer[..n]);
    }
    Ok(hasher.finalize().into())
}

/// ADR 0039 §2 step 2: check every file the release root's `SHA256SUMS`
/// lists (`<64 hex>  <path>` as `sha256sum` writes it, or `<64 hex> *<path>`),
/// each path relative, inside the root, without `..`, and no link followed
/// out of the root. `Ok(true)` when every listed file matched, `Ok(false)`
/// when the root holds no `SHA256SUMS` (it registers; `engine list` says
/// the publisher's list was absent). A missing or different file refuses the
/// installation, naming the first such file. Bounded as ADR 0008's walk (at
/// most [`MAX_FILES`] entries and [`MAX_BYTES`] bytes).
pub fn verify_checksums(root: &Path) -> Result<bool, NativeReleaseError> {
    let list = root.join(tensorfold_native::CHECKSUMS_FILE);
    let name = tensorfold_native::CHECKSUMS_FILE;
    let metadata = match std::fs::symlink_metadata(&list) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(_) => {
            return Err(NativeReleaseError(format!(
                "{} cannot be read",
                list.display()
            )))
        }
    };
    if !metadata.is_file() {
        return Err(NativeReleaseError(format!(
            "{} is not a regular file",
            list.display()
        )));
    }
    let mut bytes = Vec::new();
    std::fs::File::open(&list)
        .and_then(|file| file.take(MAX_METADATA + 1).read_to_end(&mut bytes))
        .map_err(|_| NativeReleaseError(format!("{} cannot be read", list.display())))?;
    if bytes.len() as u64 > MAX_METADATA {
        return Err(NativeReleaseError(format!(
            "{} is larger than {MAX_METADATA} bytes",
            list.display()
        )));
    }
    let text = String::from_utf8(bytes)
        .map_err(|_| NativeReleaseError(format!("{} is not UTF-8 text", list.display())))?;
    let canonical_root = root
        .canonicalize()
        .map_err(|_| NativeReleaseError(format!("{} cannot be read", root.display())))?;
    let changed = |file: &str, what: &str| {
        NativeReleaseError(format!(
            "{file}, listed in {name}, {what}: the archive was changed after it was unpacked \
             (reinstall the release from its archive)"
        ))
    };
    let mut listed = 0usize;
    let mut total = 0u64;
    for (index, line) in text.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        listed += 1;
        if listed > MAX_FILES {
            return Err(NativeReleaseError(format!(
                "{name} lists more than {MAX_FILES} files"
            )));
        }
        let entry = line
            .get(..64)
            .filter(|hex| hex.bytes().all(|b| b.is_ascii_hexdigit()))
            .zip(
                line.get(64..)
                    .and_then(|rest| rest.strip_prefix(' '))
                    .and_then(|rest| rest.strip_prefix(' ').or_else(|| rest.strip_prefix('*')))
                    .filter(|path| !path.is_empty()),
            );
        let Some((expected, file)) = entry else {
            return Err(NativeReleaseError(format!(
                "line {} of {name} is not `<sha256>  <path>`",
                index + 1
            )));
        };
        let relative = Path::new(file);
        if !relative.components().all(|c| {
            matches!(
                c,
                std::path::Component::Normal(_) | std::path::Component::CurDir
            )
        }) {
            return Err(NativeReleaseError(format!(
                "{name} lists {file}, which is not a relative path inside the release"
            )));
        }
        let path = root.join(relative);
        if std::fs::symlink_metadata(&path).is_err() {
            return Err(changed(file, "is missing"));
        }
        let Ok(target) = path.canonicalize() else {
            return Err(changed(file, "is missing"));
        };
        if !target.starts_with(&canonical_root) {
            return Err(NativeReleaseError(format!(
                "{name} lists {file}, which leads outside the release directory {}",
                root.display()
            )));
        }
        if !std::fs::metadata(&target).is_ok_and(|m| m.is_file()) {
            return Err(changed(file, "is not a regular file"));
        }
        let digest = file_sha256(&target, &mut total)?;
        if !hex::encode(digest).eq_ignore_ascii_case(expected) {
            return Err(changed(file, "differs from its checksum"));
        }
    }
    if listed == 0 {
        return Err(NativeReleaseError(format!(
            "{} lists no file",
            list.display()
        )));
    }
    Ok(true)
}

/// ADR 0039 §2 step 3: read the native binary's capabilities document
/// (`capabilities --json`), run as the version check is (60 s, cleared
/// environment, own process group) with at most
/// [`tensorfold_native::CAPABILITIES_LIMIT`] bytes of standard output, and
/// check it against `version` ([`parse_native_capabilities`]). The families
/// it lists, with their weight formats.
pub fn native_capabilities(
    executable: &Path,
    version: &str,
    timeout: Duration,
) -> Result<BTreeMap<String, Vec<String>>, NativeReleaseError> {
    let (status, output) = crate::engines::run_bounded(
        executable,
        &["capabilities", "--json"],
        false,
        timeout,
        tensorfold_native::CAPABILITIES_LIMIT,
    )
    .map_err(|error| {
        NativeReleaseError(match error {
            crate::engines::RunError::Spawn => {
                "`capabilities --json` could not be started".to_owned()
            }
            crate::engines::RunError::TimedOut => "`capabilities --json` timed out".to_owned(),
            crate::engines::RunError::Output => format!(
                "`capabilities --json` wrote more than {} bytes",
                tensorfold_native::CAPABILITIES_LIMIT
            ),
        })
    })?;
    if !status.success() {
        return Err(NativeReleaseError(
            "`capabilities --json` exited unsuccessfully".to_owned(),
        ));
    }
    parse_native_capabilities(&output, version)
}

/// ADR 0039 §2 step 3: the capabilities document must have `schema` 1,
/// `engine` `"zig"`, `version` equal to the checked one, `cuda` among
/// `backends`, every flag CapyCTL renders among `serve.flags` (with the
/// value it renders where the flag lists `values`) and every variable it
/// renders among `env`; anything missing is named. Unknown keys are fine.
/// The families, `model_type` to weight formats, as the document lists them.
pub fn parse_native_capabilities(
    output: &[u8],
    version: &str,
) -> Result<BTreeMap<String, Vec<String>>, NativeReleaseError> {
    let refuse = |what: String| {
        NativeReleaseError(format!(
            "the capabilities document (`capabilities --json`) {what}, so CapyCTL cannot \
             drive this release"
        ))
    };
    let document: serde_json::Value =
        serde_json::from_slice(output).map_err(|_| refuse("is not JSON".to_owned()))?;
    if !document.is_object() {
        return Err(refuse("is not a JSON object".to_owned()));
    }
    if document["schema"].as_u64() != Some(tensorfold_native::CAPABILITIES_SCHEMA) {
        return Err(refuse(format!(
            "has schema {} where CapyCTL reads {}",
            document["schema"],
            tensorfold_native::CAPABILITIES_SCHEMA
        )));
    }
    if document["engine"].as_str() != Some(tensorfold_native::CAPABILITIES_ENGINE) {
        return Err(refuse(format!(
            "names engine {} where CapyCTL reads {:?}",
            document["engine"],
            tensorfold_native::CAPABILITIES_ENGINE
        )));
    }
    if document["version"].as_str() != Some(version) {
        return Err(refuse(format!(
            "says version {} but the binary reports {version}",
            document["version"]
        )));
    }
    let backend = tensorfold_native::CAPABILITIES_BACKEND;
    if !document["backends"]
        .as_array()
        .is_some_and(|backends| backends.iter().any(|b| b.as_str() == Some(backend)))
    {
        return Err(refuse(format!("lists no {backend} backend")));
    }
    let flags = &document["serve"]["flags"];
    for (flag, value) in tensorfold_native::REQUIRED_FLAGS {
        let Some(entry) = flags.get(flag) else {
            return Err(refuse(format!(
                "lists no {flag} among serve.flags, a flag CapyCTL renders"
            )));
        };
        if let (Some(value), Some(values)) = (value, entry["values"].as_array()) {
            if !values.iter().any(|v| v.as_str() == Some(value)) {
                return Err(refuse(format!(
                    "does not allow {flag} {value}, which CapyCTL renders"
                )));
            }
        }
    }
    for name in tensorfold_native::REQUIRED_ENV {
        if !document["env"]
            .as_array()
            .is_some_and(|env| env.iter().any(|e| e.as_str() == Some(name)))
        {
            return Err(refuse(format!(
                "lists no {name} among env, a variable CapyCTL renders"
            )));
        }
    }
    let malformed = || refuse("has no families mapping of names to format lists".to_owned());
    let mut families = BTreeMap::new();
    for (family, formats) in document["families"].as_object().ok_or_else(malformed)? {
        let formats = formats
            .as_array()
            .ok_or_else(malformed)?
            .iter()
            .map(|format| format.as_str().map(str::to_owned).ok_or_else(malformed))
            .collect::<Result<Vec<_>, _>>()?;
        families.insert(family.clone(), formats);
    }
    Ok(families)
}

/// ADR 0039 §2 steps 2 and 3, after the version check read `version`: the
/// release's `SHA256SUMS` and its capabilities document, as the profile's
/// `native` record.
pub fn check_native_release(
    executable: &Path,
    version: &str,
    timeout: Duration,
) -> Result<tensorfold_native::NativeRegistration, NativeReleaseError> {
    let root = native_root(executable).ok_or_else(|| {
        NativeReleaseError(format!(
            "{} is not in a release's bin directory",
            executable.display()
        ))
    })?;
    let checksums_verified = verify_checksums(root)?;
    let families = native_capabilities(executable, version, timeout)?;
    Ok(tensorfold_native::NativeRegistration {
        families,
        checksums_verified,
    })
}

/// Host policy for a launch that finds its installation drifted
/// (`runtime_profiles.<name>.security.installation_drift`).
pub use capyctl_config::effective::InstallationDrift;

/// What a capability probe reported: probe labels missing per capability.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize)]
pub struct CapabilityReport {
    pub missing: BTreeMap<String, Vec<String>>,
}

impl CapabilityReport {
    /// `Some(true)` available, `Some(false)` missing, `None` not probed.
    pub fn available(&self, capability: &str) -> Option<bool> {
        self.missing.get(capability).map(Vec::is_empty)
    }

    /// The capabilities reported missing, in name order.
    pub fn missing_capabilities(&self) -> Vec<String> {
        self.missing
            .iter()
            .filter(|(_, labels)| !labels.is_empty())
            .map(|(name, _)| name.clone())
            .collect()
    }

    /// Parse the probe's one-line JSON report for `engine`, strictly.
    pub fn parse(engine: Engine, output: &[u8]) -> Option<Self> {
        let value: serde_json::Value = serde_json::from_slice(output).ok()?;
        let package = package_name(engine)?;
        if value["schema"] != PROBE_SCHEMA || value["engine"] != package {
            return None;
        }
        let names = capability_names(engine);
        let reported = value["capabilities"].as_object()?;
        if reported.len() != names.len() {
            return None;
        }
        let mut missing = BTreeMap::new();
        for name in names {
            let labels = reported.get(*name)?.as_array()?;
            if labels.len() > 64 {
                return None;
            }
            let labels = labels
                .iter()
                .map(|label| {
                    label
                        .as_str()
                        .filter(|l| {
                            !l.is_empty()
                                && l.len() <= 128
                                && l.bytes().all(|b| b.is_ascii_graphic())
                        })
                        .map(str::to_owned)
                })
                .collect::<Option<Vec<_>>>()?;
            missing.insert((*name).to_owned(), labels);
        }
        Some(Self { missing })
    }
}

/// Run the capability probe for one installation, or `None` when it cannot be
/// run or answered (no probe helper in the runtime directory, no interpreter,
/// no package, a timeout, a malformed report). `None` is unknown: it refuses
/// nothing and grants nothing. ADR 0029 §2: a llama.cpp binary has no deep-park
/// capability and nothing is run for it; its report says so. ADR 0038 §2: nor
/// is anything run for TensorRT-LLM, whose import starts MPI and CUDA.
/// `cuda_home` is the selected profile's toolkit, never the ambient one.
pub fn probe_capabilities(
    engine: Engine,
    executable: &Path,
    runtime_dir: &Path,
    cuda_home: Option<&Path>,
    timeout: Duration,
) -> Option<CapabilityReport> {
    if !probed(engine) {
        return Some(CapabilityReport {
            missing: capability_names(engine)
                .iter()
                .map(|name| ((*name).to_owned(), vec!["unsupported".to_owned()]))
                .collect(),
        });
    }
    let package = package_name(engine)?;
    let script = runtime_dir.join(PROBE_SCRIPT);
    if !std::fs::symlink_metadata(&script).is_ok_and(|m| m.is_file()) {
        return None;
    }
    // SPEC §9.1 / T21 T37: the probe runs capyctl's runtime helper under the
    // engine's interpreter, so the directory must pass the same integrity
    // check a launch does, immediately before every run. Unverified is
    // unknown: the helper is never executed.
    crate::runtime_integrity::verify(runtime_dir, &[PROBE_SCRIPT]).ok()?;
    let interpreter = interpreter(executable)?;
    let site = site_packages(engine, executable).ok()?;
    use std::os::unix::process::CommandExt;
    // Its own process group, so a timeout ends everything the probe started.
    // SPEC §9.1 / T21: the probe writes no bytecode beside the checked source
    // and inherits nothing of the agent's environment.
    let mut command = Command::new(&interpreter);
    command
        .env_clear()
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .arg("-I")
        .arg("-S")
        .arg("-B")
        .arg(&script)
        .arg(package)
        .arg(&site)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .process_group(0);
    // ADR 0018 / SPEC §9.1: admission sees the launch's selected toolkit.
    // SGLang's DeepGEMM route import needs it on newer GPU architectures.
    if let Some(cuda_home) = cuda_home {
        command.env("CUDA_HOME", cuda_home);
    }
    // ADR 0008 amendment 2026-10-17: the probe's guard runs the launch's plugin
    // closure, which accepts SGLang's own plugins only under this selection.
    if matches!(engine, Engine::Sglang) {
        command.env(
            capyctl_config::engine_env::SGLANG_PLUGINS,
            capyctl_config::engine_env::SGLANG_NO_PLUGINS,
        );
    }
    // SPEC §13.2: its own group, so registered with the role's reaper, which
    // leaves its exit status to the wait below.
    let mut child = capyctl_launchers::subreaper::spawn_direct(&mut command).ok()?;
    let mut stdout = child.stdout.take()?;
    let reader = std::thread::spawn(move || {
        let mut output = Vec::new();
        let _ = (&mut stdout)
            .take(MAX_PROBE_OUTPUT as u64 + 1)
            .read_to_end(&mut output);
        output
    });
    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(50)),
            _ => {
                if let Ok(group) = i32::try_from(child.id()) {
                    // SAFETY: signals only the probe's own process group.
                    unsafe { libc::kill(-group, libc::SIGKILL) };
                }
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
        }
    };
    // A probe that timed out is unknown; its reader is left to finish alone.
    let status = status?;
    let output = reader.join().ok()?;
    if !status.success() || output.len() > MAX_PROBE_OUTPUT {
        return None;
    }
    CapabilityReport::parse(engine, output.trim_ascii())
}

/// Registration (agent start): the installation fields one profile publishes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Registration {
    pub version: String,
    /// The baseline later launches are compared against.
    pub digest: String,
    /// `measured`, `unmeasured` or `drifted`.
    pub state: String,
    /// While `drifted`: the digest registration measured instead of the
    /// pinned one, or `unmeasured`.
    pub observed_digest: String,
}

impl Registration {
    /// Fill a published profile's installation fields.
    pub fn write(self, status: &mut capyctl_protocol::pb::RuntimeProfileStatus) {
        status.installation_version = self.version;
        status.installation_digest = self.digest;
        status.installation_state = self.state;
        status.installation_observed_digest = self.observed_digest;
    }
}

/// Registration (agent start): measure one profile's installation. A
/// measurement that fails is `unmeasured`, never a refusal. ADR 0031 §3: a
/// custom engine is measured with its manifest; one without a valid manifest
/// is `unmeasured`. ADR 0031 §8: a custom profile's pinned installation
/// digest (the one the operator approved) is the baseline, never the fresh
/// measurement; a measurement that differs, or none, is `drifted` from
/// registration on. ADR 0039 §2: a native TensorFold profile (`line`) is
/// measured from its release root.
pub fn registration(
    measurer: &InstallationMeasurer,
    engine: Option<Engine>,
    line: TensorfoldLine,
    executable: &Path,
    custom: Option<&capyctl_config::custom::CustomProfile>,
) -> Registration {
    let measured = match engine {
        Some(Engine::Custom) if custom.is_none() => None,
        Some(engine) => measurer
            .measure_profile(engine, line, executable, custom.map(|c| &c.manifest))
            .ok(),
        None => None,
    };
    let pinned = custom.and_then(|c| c.installation_digest.as_deref());
    match (pinned, measured) {
        (None, Some(fingerprint)) => Registration {
            version: fingerprint.version,
            digest: fingerprint.digest,
            state: "measured".into(),
            observed_digest: String::new(),
        },
        (None, None) => Registration {
            version: String::new(),
            digest: String::new(),
            state: "unmeasured".into(),
            observed_digest: String::new(),
        },
        (Some(pinned), Some(fingerprint)) if fingerprint.digest == pinned => Registration {
            version: fingerprint.version,
            digest: pinned.to_owned(),
            state: "measured".into(),
            observed_digest: String::new(),
        },
        (Some(pinned), measured) => {
            let (version, observed_digest) = measured.map_or_else(
                || (String::new(), UNMEASURED.to_owned()),
                |fingerprint| (fingerprint.version, fingerprint.digest),
            );
            Registration {
                version,
                digest: pinned.to_owned(),
                state: "drifted".into(),
                observed_digest,
            }
        }
    }
}

/// ADR 0031 §3: a custom engine's profile's `custom` block, validated with
/// its digest, else `None`.
pub fn custom_profile(
    profile: &serde_json::Value,
) -> Option<capyctl_config::custom::CustomProfile> {
    if profile["engine"].as_str() != Some(Engine::Custom.name()) {
        return None;
    }
    capyctl_config::custom::CustomProfile::from_value(profile.get("custom")?).ok()
}

/// ADR 0031 §3: the manifest a custom engine's profile carries (its
/// `custom` block, validated with its digest), else `None`.
pub fn custom_manifest(profile: &serde_json::Value) -> Option<CustomManifest> {
    custom_profile(profile).map(|custom| custom.manifest)
}

/// Fill one published profile's installation fields from its host document
/// entry (`engine`, `executable`, ADR 0039 §1 its TensorFold `line` and, ADR
/// 0031 §3, a custom engine's `custom` block with its manifest and pinned
/// installation digest).
pub fn register_profile(
    measurer: &InstallationMeasurer,
    profile: &serde_json::Value,
    status: &mut capyctl_protocol::pb::RuntimeProfileStatus,
) {
    let engine = serde_json::from_value::<Engine>(profile["engine"].clone()).ok();
    let line = capyctl_config::registration::profile_line(profile);
    let executable = Path::new(profile["executable"].as_str().unwrap_or(""));
    let custom = custom_profile(profile);
    registration(measurer, engine, line, executable, custom.as_ref()).write(status);
}

/// What an observed digest reads as when the installation could not be
/// measured at launch.
pub const UNMEASURED: &str = "unmeasured";

/// The host's registered installations and what its launches found since.
pub struct InstallationRegistry {
    measurer: InstallationMeasurer,
    /// Profile name → digest measured at registration.
    registered: BTreeMap<String, String>,
    /// ADR 0031 §3: profile name → the manifest a custom engine's launch is
    /// measured with (its `environment` root).
    custom: BTreeMap<String, CustomManifest>,
    /// ADR 0039 §2: the profiles on TensorFold's native line, measured from
    /// their release root.
    native: BTreeSet<String>,
    /// Profile name → the digest a launch measured instead (drift).
    drift: Mutex<BTreeMap<String, String>>,
    /// ADR 0033 §1: profile name → the LMCache digest the last launch-time
    /// check measured instead of the registered one, while drifted.
    lmcache_drift: Mutex<BTreeMap<String, String>>,
    /// Profile name → (installation digest probed, report).
    capabilities: Mutex<BTreeMap<String, (String, CapabilityReport)>>,
    probe_timeout: Duration,
}

impl InstallationRegistry {
    /// The fingerprints this host registered, from its published inventory,
    /// with the custom engines' manifests its document carries. ADR 0031 §8:
    /// a profile registered `drifted` (its pinned digest was measured
    /// differently, or not at all) keeps the pinned digest as its baseline
    /// and stands drifted until a launch measures it as pinned.
    pub fn from_inventory(inventory: &capyctl_protocol::pb::ReportInventory) -> Self {
        let document =
            serde_json::from_str::<serde_json::Value>(&inventory.approved_host_config_json)
                .unwrap_or_default();
        let registered = |p: &&capyctl_protocol::pb::RuntimeProfileStatus| {
            matches!(p.installation_state.as_str(), "measured" | "drifted")
                && !p.installation_digest.is_empty()
        };
        let registry = Self {
            measurer: InstallationMeasurer::new(),
            registered: inventory
                .profiles
                .iter()
                .filter(registered)
                .map(|p| (p.name.clone(), p.installation_digest.clone()))
                .collect(),
            custom: BTreeMap::new(),
            native: BTreeSet::new(),
            drift: Mutex::new(
                inventory
                    .profiles
                    .iter()
                    .filter(registered)
                    .filter(|p| {
                        p.installation_state == "drifted"
                            && !p.installation_observed_digest.is_empty()
                    })
                    .map(|p| (p.name.clone(), p.installation_observed_digest.clone()))
                    .collect(),
            ),
            lmcache_drift: Mutex::default(),
            capabilities: Mutex::default(),
            probe_timeout: PROBE_TIMEOUT,
        };
        match document["runtime_profiles"].as_object() {
            Some(profiles) => registry.with_profiles(profiles),
            None => registry,
        }
    }

    /// ADR 0031 §3: the custom engines' manifests among `profiles` (a host
    /// document's `runtime_profiles`), so their launches measure what their
    /// registration measured. ADR 0039 §2: and the native TensorFold
    /// profiles, so their launches measure the release root.
    pub fn with_profiles(mut self, profiles: &serde_json::Map<String, serde_json::Value>) -> Self {
        for (name, profile) in profiles {
            if let Some(manifest) = custom_manifest(profile) {
                self.custom.insert(name.clone(), manifest);
            }
            if capyctl_config::registration::profile_line(profile).is_native() {
                self.native.insert(name.clone());
            }
        }
        self
    }

    /// ADR 0039 §1: `profile`'s TensorFold line, as its document states it.
    fn line(&self, profile: &str) -> TensorfoldLine {
        if self.native.contains(profile) {
            TensorfoldLine::Native
        } else {
            TensorfoldLine::Python
        }
    }

    /// ADR 0031 §3: `profile` is a custom engine measured with `manifest`.
    pub fn with_custom(mut self, profile: &str, manifest: CustomManifest) -> Self {
        self.custom.insert(profile.to_owned(), manifest);
        self
    }

    /// ADR 0039 §2: `profile` is on TensorFold's `line` (a native profile is
    /// measured from its release root).
    pub fn with_line(mut self, profile: &str, line: TensorfoldLine) -> Self {
        if line.is_native() {
            self.native.insert(profile.to_owned());
        } else {
            self.native.remove(profile);
        }
        self
    }

    pub fn with_probe_timeout(mut self, timeout: Duration) -> Self {
        self.probe_timeout = timeout;
        self
    }

    /// Measure `profile`'s installation for a launch. Drift from the
    /// registered digest is recorded (and cleared when it measures as
    /// registered again); it refuses only under `installation_drift: refuse`.
    /// Returns the digest measured now (empty when it could not be measured),
    /// which keys the capability cache. ADR 0031 §3: a custom engine is
    /// measured with the manifest its profile carries. ADR 0039 §2: a native
    /// TensorFold profile's release root is measured, as at registration.
    /// #235: an editable SGLang can never load through the protected entry,
    /// so it is refused regardless of drift policy. The enrolled-host caller
    /// withholds this code from a server that cannot accept it (ADR 0017).
    pub fn verify(
        &self,
        profile: &str,
        engine: Engine,
        executable: &Path,
        policy: InstallationDrift,
    ) -> Result<String, &'static str> {
        if let Some(reason) = unsupported_installation(engine, executable) {
            return Err(reason);
        }
        let custom = self.custom.get(profile);
        let measured = if engine == Engine::Custom && custom.is_none() {
            Err(FingerprintError::NotFound)
        } else {
            self.measurer
                .measure_profile(engine, self.line(profile), executable, custom)
        };
        let observed = measured
            .as_ref()
            .map_or_else(|_| UNMEASURED.to_owned(), |f| f.digest.clone());
        if let Some(registered) = self.registered.get(profile) {
            let mut drift = self.drift.lock().map_err(|_| "unauthorized")?;
            if observed != *registered {
                drift.insert(profile.to_owned(), observed.clone());
                if policy == InstallationDrift::Refuse {
                    return Err("installation_drift");
                }
            } else {
                drift.remove(profile);
            }
        }
        Ok(measured.map(|f| f.digest).unwrap_or_default())
    }

    /// The capability report for `profile` at installation digest `key`:
    /// cached, or probed now under the installation's interpreter. `None` is
    /// unknown. ADR 0039 §2: a native TensorFold profile has no interpreter
    /// and nothing is run for it; it has no park path, which its report says.
    pub fn capabilities(
        &self,
        profile: &str,
        key: &str,
        engine: Engine,
        executable: &Path,
        runtime_dir: &Path,
        cuda_home: Option<&Path>,
    ) -> Option<CapabilityReport> {
        if let Some((cached, report)) = self.capabilities.lock().ok()?.get(profile) {
            if cached == key {
                return Some(report.clone());
            }
        }
        let report = if engine == Engine::Tensorfold && self.line(profile).is_native() {
            native_capability_report()
        } else {
            probe_capabilities(
                engine,
                executable,
                runtime_dir,
                cuda_home,
                self.probe_timeout,
            )?
        };
        self.capabilities
            .lock()
            .ok()?
            .insert(profile.to_owned(), (key.to_owned(), report.clone()));
        Some(report)
    }

    /// Record a report directly (a probe run elsewhere, or a test).
    pub fn record_capabilities(&self, profile: &str, key: &str, report: CapabilityReport) {
        if let Ok(mut capabilities) = self.capabilities.lock() {
            capabilities.insert(profile.to_owned(), (key.to_owned(), report));
        }
    }

    /// The last report recorded for `profile`, whatever digest it was for.
    pub fn last_capabilities(&self, profile: &str) -> Option<CapabilityReport> {
        self.capabilities
            .lock()
            .ok()?
            .get(profile)
            .map(|(_, report)| report.clone())
    }

    /// The digest `profile` registered: measured at registration or, ADR
    /// 0031 §8, the pinned one a custom profile carries.
    pub fn registered(&self, profile: &str) -> Option<&str> {
        self.registered.get(profile).map(String::as_str)
    }

    /// The digest a launch last measured instead of the registered one, while
    /// `profile` stands drifted.
    pub fn drifted(&self, profile: &str) -> Option<String> {
        self.drift.lock().ok()?.get(profile).cloned()
    }

    /// ADR 0033 §1: the launch-time check of `profile`'s LMCache
    /// ([`crate::lmcache_install::check_lmcache`]) for a launch rendering
    /// `residency` (ADR 0034 §1). A digest other than the
    /// registered one is drift, handled as the engine package's is (ADR
    /// 0008): flagged on the role log, and refused `installation_drift` only
    /// under `installation_drift: refuse`. The inner result is the check's
    /// verdict.
    pub fn verify_lmcache(
        &self,
        profile: &str,
        engine: Engine,
        executable: &Path,
        registered: Option<&capyctl_config::lmcache::LmcacheRegistration>,
        residency: capyctl_config::effective::Residency,
        policy: InstallationDrift,
    ) -> Result<
        Result<crate::lmcache_install::LmcacheInstall, crate::lmcache_install::LmcacheCheckFailure>,
        &'static str,
    > {
        let checked = crate::lmcache_install::check_lmcache(
            &self.measurer,
            engine,
            executable,
            registered,
            residency,
        );
        // ADR 0033 §1: the drift stands in status until a check measures
        // the registered digest again.
        if let (Ok(install), Ok(mut drift)) = (checked.as_ref(), self.lmcache_drift.lock()) {
            if install.drifted {
                drift.insert(profile.to_owned(), install.digest.clone());
            } else {
                drift.remove(profile);
            }
        }
        if let Some(install) = checked.as_ref().ok().filter(|install| install.drifted) {
            capyctl_domain::role_log::notice(
                capyctl_domain::role_log::Level::Warning,
                &format!(
                    "LMCache in profile {profile} drifted from its registration: measured {}",
                    install.digest
                ),
            );
            if policy == InstallationDrift::Refuse {
                return Err("installation_drift");
            }
        }
        Ok(checked)
    }

    /// Status: overlay drift and missing capabilities on published profiles.
    pub fn overlay(&self, profiles: &mut [capyctl_protocol::pb::RuntimeProfileStatus]) {
        let drift = self.drift.lock().map(|d| d.clone()).unwrap_or_default();
        let lmcache_drift = self
            .lmcache_drift
            .lock()
            .map(|d| d.clone())
            .unwrap_or_default();
        let capabilities = self
            .capabilities
            .lock()
            .map(|c| c.clone())
            .unwrap_or_default();
        for profile in profiles {
            if let Some(observed) = drift.get(&profile.name) {
                profile.installation_state = "drifted".into();
                profile.installation_observed_digest = observed.clone();
            } else if profile.installation_state == "drifted" {
                profile.installation_state = "measured".into();
                profile.installation_observed_digest.clear();
            }
            if let Some((_, report)) = capabilities.get(&profile.name) {
                profile.capabilities_missing = report.missing_capabilities();
            }
            profile.lmcache_observed_digest = lmcache_drift
                .get(&profile.name)
                .cloned()
                .unwrap_or_default();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    // T41: the TensorFold probe report parses with its three capabilities.
    #[test]
    fn a_tensorfold_probe_report_parses() {
        let good = br#"{"schema":"capyctl/engine-capabilities/v1","engine":"tensorfold","capabilities":{"core":[],"deep_park":["unsupported"],"metrics":[]}}"#;
        let report = CapabilityReport::parse(Engine::Tensorfold, good).unwrap();
        assert_eq!(report.available("core"), Some(true));
        assert_eq!(report.available("deep_park"), Some(false));
    }

    /// A synthetic virtual environment with an engine package tree.
    fn venv(engine: Engine, version: &str) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::write(bin.join("python3"), "").unwrap();
        let site = dir.path().join("lib/python3.12/site-packages");
        let name = package_name(engine).unwrap();
        let package = site.join(name);
        std::fs::create_dir_all(package.join("srt/__pycache__")).unwrap();
        std::fs::write(package.join("__init__.py"), "# custom build\n").unwrap();
        std::fs::write(
            package.join("srt/server_args.py"),
            "class ServerArgs: pass\n",
        )
        .unwrap();
        std::fs::write(
            package.join("srt/__pycache__/server_args.cpython-312.pyc"),
            "x",
        )
        .unwrap();
        let dist = site.join(format!("{name}-{version}.dist-info"));
        std::fs::create_dir_all(&dist).unwrap();
        std::fs::write(
            dist.join("METADATA"),
            format!("Name: x\nVersion: {version}\n"),
        )
        .unwrap();
        // A sibling package whose name shares the prefix is not the engine.
        std::fs::create_dir_all(site.join("sglang_kernel-0.4.7.dist-info")).unwrap();
        dir
    }

    // T21 T22: registration records version and a manifest digest; bytecode
    // caches and permission bits never enter it.
    #[test]
    fn a_custom_build_is_fingerprinted_by_version_and_manifest() {
        let dir = venv(Engine::Sglang, "0.5.20+custom");
        let measurer = InstallationMeasurer::new();
        let executable = dir.path().join("bin/python3");
        let first = measurer.measure(Engine::Sglang, &executable).unwrap();
        assert_eq!(first.version, "0.5.20+custom");
        assert!(first.digest.starts_with(DIGEST_PREFIX));
        assert_eq!(first.files, 2);
        // A rewritten bytecode cache is not drift.
        std::fs::write(
            dir.path().join(
                "lib/python3.12/site-packages/sglang/srt/__pycache__/server_args.cpython-312.pyc",
            ),
            "rewritten",
        )
        .unwrap();
        assert_eq!(
            measurer.measure(Engine::Sglang, &executable).unwrap(),
            first
        );
        // T37: a group-writable installation is measured like any other; no
        // permission rule applies to engine installation files.
        for entry in [
            "lib",
            "lib/python3.12/site-packages/sglang",
            "lib/python3.12/site-packages/sglang/srt/server_args.py",
        ] {
            let path = dir.path().join(entry);
            let mode = if path.is_dir() { 0o775 } else { 0o664 };
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
        }
        assert_eq!(
            measurer.measure(Engine::Sglang, &executable).unwrap(),
            first
        );
        // A second measurer (no cache) computes the same digest.
        assert_eq!(
            InstallationMeasurer::new()
                .measure(Engine::Sglang, &executable)
                .unwrap(),
            first
        );
    }

    // T53 — SPEC §8.1: the noneditable PR install copies code into
    // site-packages; patching only its retained source is not installed drift.
    #[test]
    fn an_inkling_build_measures_installed_code_not_its_source_checkout() {
        let dir = venv(Engine::Sglang, "0.0.0.dev1+g92e894ef9");
        let executable = dir.path().join("bin/python3");
        let site = dir.path().join("lib/python3.12/site-packages");
        std::fs::write(
            site.join("sglang-0.0.0.dev1+g92e894ef9.dist-info/direct_url.json"),
            r#"{"url":"file:///home/me/source/python","dir_info":{}}"#,
        )
        .unwrap();
        let source = dir
            .path()
            .join(".cache/src/sglang/python/sglang/inkling2.py");
        std::fs::create_dir_all(source.parent().unwrap()).unwrap();
        std::fs::write(&source, "# original loader\n").unwrap();
        let installed = site.join("sglang/inkling2.py");
        std::fs::copy(&source, &installed).unwrap();
        assert_eq!(unsupported_installation(Engine::Sglang, &executable), None);
        let measurer = InstallationMeasurer::new();
        let mut status = capyctl_protocol::pb::RuntimeProfileStatus {
            name: "inkling".into(),
            ..Default::default()
        };
        register_profile(
            &measurer,
            &serde_json::json!({"engine": "sglang", "executable": executable}),
            &mut status,
        );
        assert_eq!(status.installation_version, "0.0.0.dev1+g92e894ef9");
        assert_eq!(status.installation_state, "measured");
        let digest = status.installation_digest.clone();
        let registry =
            InstallationRegistry::from_inventory(&capyctl_protocol::pb::ReportInventory {
                profiles: vec![status],
                ..Default::default()
            });
        std::fs::write(&source, "# FP8 attention loader patch\n").unwrap();
        assert_eq!(
            registry.verify(
                "inkling",
                Engine::Sglang,
                &executable,
                InstallationDrift::Refuse
            ),
            Ok(digest)
        );
        // Applying that same patch to the installed package changes the
        // fingerprint even though METADATA still reports the same version.
        std::fs::copy(&source, &installed).unwrap();
        assert_eq!(
            registry.verify(
                "inkling",
                Engine::Sglang,
                &executable,
                InstallationDrift::Refuse
            ),
            Err("installation_drift")
        );
        assert_eq!(
            measurer
                .measure(Engine::Sglang, &executable)
                .unwrap()
                .version,
            "0.0.0.dev1+g92e894ef9"
        );
    }

    // T53 — SPEC §9.2: a development version never bypasses the editable
    // refusal; the protected entry does not execute source-discovery hooks.
    #[test]
    fn an_editable_inkling_development_build_remains_refused() {
        let dir = venv(Engine::Sglang, "0.0.0.dev1+g92e894ef9");
        let executable = dir.path().join("bin/python3");
        let site = dir.path().join("lib/python3.12/site-packages");
        let checkout = dir.path().join(".cache/src/sglang/python/sglang");
        std::fs::create_dir_all(checkout.parent().unwrap()).unwrap();
        std::fs::rename(site.join("sglang"), &checkout).unwrap();
        std::fs::write(
            site.join("sglang-0.0.0.dev1+g92e894ef9.dist-info/direct_url.json"),
            r#"{"url":"file:///home/me/source/python","dir_info":{"editable":true}}"#,
        )
        .unwrap();
        assert_eq!(
            InstallationMeasurer::new().measure(Engine::Sglang, &executable),
            Err(FingerprintError::NotFound)
        );
        let registry = InstallationRegistry::from_inventory(&Default::default());
        for policy in [InstallationDrift::Warn, InstallationDrift::Refuse] {
            assert_eq!(
                registry.verify("inkling", Engine::Sglang, &executable, policy),
                Err(EDITABLE_REFUSAL)
            );
        }
    }

    // T21 T22: any change to the package's files is a different digest.
    #[test]
    fn a_changed_file_changes_the_digest() {
        let dir = venv(Engine::Vllm, "0.29.0");
        let measurer = InstallationMeasurer::new();
        let executable = dir.path().join("bin/vllm");
        std::fs::write(&executable, "").unwrap();
        let before = measurer.measure(Engine::Vllm, &executable).unwrap();
        std::fs::write(
            dir.path()
                .join("lib/python3.12/site-packages/vllm/srt/server_args.py"),
            "class ServerArgs: patched = True\n",
        )
        .unwrap();
        let after = measurer.measure(Engine::Vllm, &executable).unwrap();
        assert_ne!(before.digest, after.digest);
        assert_eq!(before.version, after.version);
    }

    #[test]
    fn an_installation_without_the_package_is_not_found() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("bin")).unwrap();
        assert_eq!(
            InstallationMeasurer::new().measure(Engine::Sglang, &dir.path().join("bin/python3")),
            Err(FingerprintError::NotFound)
        );
    }

    /// #198: an environment whose SGLang is installed in editable mode, as
    /// the lmsysorg/sglang image leaves it: dist-info and `marker` in
    /// site-packages, the package in a checkout outside the environment.
    fn editable_venv(marker: &str, body: &str) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("bin")).unwrap();
        std::fs::write(dir.path().join("bin/python3"), "").unwrap();
        let checkout = dir.path().join("sgl-workspace/sglang/python/sglang");
        std::fs::create_dir_all(checkout.join("srt")).unwrap();
        std::fs::write(checkout.join("__init__.py"), "").unwrap();
        let site = dir.path().join("lib/python3.12/site-packages");
        let dist = site.join("sglang-0.5.22.dist-info");
        std::fs::create_dir_all(&dist).unwrap();
        std::fs::write(dist.join("METADATA"), "Name: sglang\nVersion: 0.5.22\n").unwrap();
        std::fs::write(site.join(marker), body).unwrap();
        dir
    }

    // T21 T22 — ADR 0008 / #235: the shared launch check refuses editable
    // SGLang under both drift policies; the enrolled-host caller gates the
    // refusal against the connected server's capabilities (ADR 0017).
    #[test]
    fn an_editable_sglang_is_refused_at_every_launch_whatever_the_policy() {
        let checkout = "/sgl-workspace/sglang/python";
        for (marker, body) in [
            (
                "__editable__.sglang-0.5.22.pth",
                "import __editable___sglang_0_5_22_finder; __editable___sglang_0_5_22_finder.install()\n".to_owned(),
            ),
            (
                "__editable___sglang_0_5_22_finder.py",
                format!("MAPPING = {{'sglang': '{checkout}/sglang'}}\n"),
            ),
            ("sglang.egg-link", format!("{checkout}\n.\n")),
            (
                "sglang-0.5.22.dist-info/direct_url.json",
                format!(r#"{{"url": "file://{checkout}", "dir_info": {{"editable": true}}}}"#),
            ),
        ] {
            let dir = editable_venv(marker, &body);
            let executable = dir.path().join("bin/python3");
            assert_eq!(
                unsupported_installation(Engine::Sglang, &executable),
                Some(EDITABLE_REFUSAL),
                "{marker}"
            );
            let measurer = InstallationMeasurer::new();
            assert_eq!(
                measurer.measure(Engine::Sglang, &executable),
                Err(FingerprintError::NotFound)
            );
            let mut status = capyctl_protocol::pb::RuntimeProfileStatus {
                name: "local".into(),
                ..Default::default()
            };
            register_profile(
                &measurer,
                &serde_json::json!({"engine": "sglang", "executable": executable}),
                &mut status,
            );
            assert_eq!(status.installation_state, "unmeasured");
            let registered = InstallationRegistry::from_inventory(&capyctl_protocol::pb::ReportInventory {
                profiles: vec![status],
                ..Default::default()
            });
            for policy in [InstallationDrift::Warn, InstallationDrift::Refuse] {
                assert_eq!(
                    registered.verify("local", Engine::Sglang, &executable, policy),
                    Err(EDITABLE_REFUSAL),
                    "{marker}"
                );
                assert_eq!(
                    InstallationRegistry::from_inventory(&Default::default())
                        .verify("local", Engine::Sglang, &executable, policy),
                    Err(EDITABLE_REFUSAL),
                    "{marker}"
                );
            }
            // vLLM runs with site processing, so its editable install loads.
            assert_eq!(unsupported_installation(Engine::Vllm, &executable), None);
        }

        // A non-editable direct URL (a local wheel or directory) is not one.
        let dir = editable_venv(
            "sglang-0.5.22.dist-info/direct_url.json",
            r#"{"url": "file:///wheels", "dir_info": {}}"#,
        );
        let executable = dir.path().join("bin/python3");
        assert_eq!(unsupported_installation(Engine::Sglang, &executable), None);
        assert_eq!(
            InstallationRegistry::from_inventory(&Default::default()).verify(
                "local",
                Engine::Sglang,
                &executable,
                InstallationDrift::Refuse
            ),
            Ok(String::new())
        );

        // A regular package in site-packages is what the entry imports; a
        // stale editable hook beside it changes nothing.
        let dir = venv(Engine::Sglang, "0.5.22");
        let site = dir.path().join("lib/python3.12/site-packages");
        std::fs::write(site.join("__editable__.sglang-0.5.21.pth"), "import x\n").unwrap();
        let executable = dir.path().join("bin/python3");
        assert_eq!(unsupported_installation(Engine::Sglang, &executable), None);
        assert!(InstallationRegistry::from_inventory(&Default::default())
            .verify(
                "local",
                Engine::Sglang,
                &executable,
                InstallationDrift::Refuse
            )
            .unwrap()
            .starts_with(DIGEST_PREFIX));
    }

    // T21 #198 (review): sgl-router's editable hook names
    // `__editable___sglang_router_<version>_finder.py`, which is not SGLang's;
    // and a `site-packages/sglang` that is a link to a package directory is
    // imported by the entry through the link, so neither is refused (the link
    // is still `unmeasured`: measurement never follows links).
    #[test]
    fn another_distributions_hook_and_a_linked_package_are_not_refused() {
        let router = [
            ("__editable__.sglang_router-0.3.1.pth", "import x\n"),
            (
                "__editable___sglang_router_0_3_1_finder.py",
                "MAPPING = {}\n",
            ),
        ];
        let dir = editable_venv(router[0].0, router[0].1);
        let site = dir.path().join("lib/python3.12/site-packages");
        std::fs::write(site.join(router[1].0), router[1].1).unwrap();
        let executable = dir.path().join("bin/python3");
        assert_eq!(unsupported_installation(Engine::Sglang, &executable), None);

        // SGLang's package linked into site-packages, beside sgl-router's
        // hooks and even a stale SGLang one.
        let checkout = dir.path().join("sgl-workspace/sglang/python/sglang");
        std::os::unix::fs::symlink(&checkout, site.join("sglang")).unwrap();
        std::fs::write(site.join("__editable__.sglang-0.5.21.pth"), "import x\n").unwrap();
        assert_eq!(unsupported_installation(Engine::Sglang, &executable), None);
        assert_eq!(
            InstallationMeasurer::new().measure(Engine::Sglang, &executable),
            Err(FingerprintError::NotFound)
        );
        assert_eq!(
            InstallationRegistry::from_inventory(&Default::default()).verify(
                "local",
                Engine::Sglang,
                &executable,
                InstallationDrift::Refuse
            ),
            Ok(String::new())
        );
        // A link to nothing is no package: the stale hook is SGLang's own.
        std::fs::remove_file(site.join("sglang")).unwrap();
        std::os::unix::fs::symlink(dir.path().join("gone"), site.join("sglang")).unwrap();
        assert_eq!(
            unsupported_installation(Engine::Sglang, &executable),
            Some(EDITABLE_REFUSAL)
        );
    }

    // T21 T22: drift is flagged in status and refused only when the host
    // policy says `refuse`; a later launch that measures as registered clears it.
    #[test]
    fn drift_is_flagged_and_refused_only_under_the_refuse_policy() {
        let dir = venv(Engine::Sglang, "0.5.20");
        let executable = dir.path().join("bin/python3");
        let measurer = InstallationMeasurer::new();
        let mut status = capyctl_protocol::pb::RuntimeProfileStatus {
            name: "local".into(),
            ..Default::default()
        };
        register_profile(
            &measurer,
            &serde_json::json!({"engine": "sglang", "executable": executable}),
            &mut status,
        );
        assert_eq!(status.installation_state, "measured");
        assert_eq!(status.installation_version, "0.5.20");
        let registered = status.installation_digest.clone();
        let inventory = capyctl_protocol::pb::ReportInventory {
            profiles: vec![status.clone()],
            ..Default::default()
        };
        let registry = InstallationRegistry::from_inventory(&inventory);
        assert_eq!(
            registry.verify(
                "local",
                Engine::Sglang,
                &executable,
                InstallationDrift::Warn
            ),
            Ok(registered.clone())
        );
        let file = dir
            .path()
            .join("lib/python3.12/site-packages/sglang/__init__.py");
        std::fs::write(&file, "# patched after registration\n").unwrap();
        let observed = registry
            .verify(
                "local",
                Engine::Sglang,
                &executable,
                InstallationDrift::Warn,
            )
            .unwrap();
        assert_ne!(observed, registered);
        let mut profiles = vec![status.clone()];
        registry.overlay(&mut profiles);
        assert_eq!(profiles[0].installation_state, "drifted");
        assert_eq!(profiles[0].installation_observed_digest, observed);
        assert_eq!(profiles[0].installation_digest, registered);
        assert_eq!(
            registry.verify(
                "local",
                Engine::Sglang,
                &executable,
                InstallationDrift::Refuse
            ),
            Err("installation_drift")
        );
        std::fs::write(&file, "# custom build\n").unwrap();
        registry
            .verify(
                "local",
                Engine::Sglang,
                &executable,
                InstallationDrift::Refuse,
            )
            .unwrap();
        registry.overlay(&mut profiles);
        assert_eq!(profiles[0].installation_state, "measured");
        assert!(profiles[0].installation_observed_digest.is_empty());
        // An unregistered (unmeasured) installation is never drift.
        let unregistered = InstallationRegistry::from_inventory(&Default::default());
        std::fs::write(&file, "# anything\n").unwrap();
        unregistered
            .verify(
                "local",
                Engine::Sglang,
                &executable,
                InstallationDrift::Refuse,
            )
            .unwrap();
    }

    #[test]
    fn a_probe_report_parses_strictly() {
        let good = br#"{"schema":"capyctl/engine-capabilities/v1","engine":"sglang","capabilities":{"core":[],"deep_park":["route:/release_memory_occupation"],"metrics":[],"observation":[]}}"#;
        let report = CapabilityReport::parse(Engine::Sglang, good).unwrap();
        assert_eq!(report.available("core"), Some(true));
        assert_eq!(report.available("deep_park"), Some(false));
        assert_eq!(report.missing_capabilities(), vec!["deep_park".to_owned()]);
        for bad in [
            &br#"{"schema":"other","engine":"sglang","capabilities":{}}"#[..],
            br#"{"schema":"capyctl/engine-capabilities/v1","engine":"vllm","capabilities":{"core":[],"deep_park":[],"metrics":[],"observation":[]}}"#,
            br#"{"schema":"capyctl/engine-capabilities/v1","engine":"sglang","capabilities":{"core":[]}}"#,
            br#"{"schema":"capyctl/engine-capabilities/v1","engine":"sglang","capabilities":{"core":[1],"deep_park":[],"metrics":[],"observation":[]}}"#,
            b"not json",
        ] {
            assert_eq!(CapabilityReport::parse(Engine::Sglang, bad), None);
        }
    }

    // T21 T37: SPEC §9.1. The probe executes capyctl's runtime helper, so the
    // runtime directory is verified first; an untrusted one is never run.
    #[test]
    fn the_probe_never_runs_an_unverified_runtime_directory() {
        let dir = venv(Engine::Sglang, "0.5.20");
        let runtime = tempfile::tempdir().unwrap();
        std::fs::set_permissions(runtime.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let executable = dir.path().join("bin/python3");
        let marker = runtime.path().join("ran");
        capyctl_config::test_support::write_executable(
            &executable,
            format!("#!/bin/sh\ntouch '{}'\n", marker.display()),
            0o755,
        )
        .unwrap();
        let script = runtime.path().join(PROBE_SCRIPT);
        std::fs::write(&script, "# helper\n").unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o666)).unwrap();
        assert_eq!(
            probe_capabilities(
                Engine::Sglang,
                &executable,
                runtime.path(),
                None,
                PROBE_TIMEOUT
            ),
            None
        );
        assert!(!marker.exists(), "an unverified helper was executed");
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o644)).unwrap();
        std::fs::write(runtime.path().join("stale.pyc"), "x").unwrap();
        assert_eq!(
            probe_capabilities(
                Engine::Sglang,
                &executable,
                runtime.path(),
                None,
                PROBE_TIMEOUT
            ),
            None
        );
        assert!(!marker.exists(), "an unverified helper was executed");
    }

    // T21 T22: the probe runs the installation's interpreter on capyctl's helper
    // and its answer is parsed; a helper that is absent or silent is unknown.
    #[test]
    fn the_probe_runs_the_installation_interpreter_and_unknown_refuses_nothing() {
        let dir = venv(Engine::Sglang, "0.5.20");
        let runtime = tempfile::tempdir().unwrap();
        let executable = dir.path().join("bin/python3");
        assert_eq!(
            probe_capabilities(
                Engine::Sglang,
                &executable,
                runtime.path(),
                None,
                PROBE_TIMEOUT
            ),
            None,
            "no probe helper in the runtime directory"
        );
        std::fs::write(runtime.path().join(PROBE_SCRIPT), "# helper\n").unwrap();
        // The probe runs only from a verified runtime directory (owner-only
        // whatever the umask).
        std::fs::set_permissions(runtime.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::set_permissions(
            runtime.path().join(PROBE_SCRIPT),
            std::fs::Permissions::from_mode(0o644),
        )
        .unwrap();
        capyctl_config::test_support::write_executable(
            &executable,
            "#!/bin/sh\necho '{\"schema\":\"capyctl/engine-capabilities/v1\",\"engine\":\"sglang\",\
             \"capabilities\":{\"core\":[],\"deep_park\":[\"torch_memory_saver\"],\"metrics\":[],\
             \"observation\":[]}}'\n",
            0o755,
        )
        .unwrap();
        let report = probe_capabilities(
            Engine::Sglang,
            &executable,
            runtime.path(),
            None,
            PROBE_TIMEOUT,
        )
        .unwrap();
        assert_eq!(report.available("deep_park"), Some(false));
        capyctl_config::test_support::write_executable(&executable, "#!/bin/sh\nsleep 5\n", 0o755)
            .unwrap();
        assert_eq!(
            probe_capabilities(
                Engine::Sglang,
                &executable,
                runtime.path(),
                None,
                Duration::from_millis(200)
            ),
            None,
            "a probe that does not answer in time is unknown"
        );
    }

    // T21, ADR 0008 amendment 2026-10-17: the SGLang probe's plugin closure
    // sees the launch's plugin selection (SGLang 0.5.22 installs plugins of
    // its own); no other engine's probe is given it.
    #[test]
    fn only_the_sglang_probe_carries_the_plugin_selection() {
        for (engine, expected) in [
            (
                Engine::Sglang,
                capyctl_config::engine_env::SGLANG_NO_PLUGINS,
            ),
            (Engine::Vllm, "unset"),
        ] {
            let dir = venv(engine, "0.5.22");
            let runtime = tempfile::tempdir().unwrap();
            std::fs::set_permissions(runtime.path(), std::fs::Permissions::from_mode(0o700))
                .unwrap();
            let script = runtime.path().join(PROBE_SCRIPT);
            std::fs::write(&script, "# helper\n").unwrap();
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o644)).unwrap();
            let executable = dir.path().join("bin/python3");
            let seen = dir.path().join("seen");
            capyctl_config::test_support::write_executable(
                &executable,
                format!(
                    "#!/bin/sh\nprintf '%s' \"${{SGLANG_PLUGINS-unset}}\" > '{}'\n",
                    seen.display()
                ),
                0o755,
            )
            .unwrap();
            assert_eq!(
                probe_capabilities(engine, &executable, runtime.path(), None, PROBE_TIMEOUT),
                None
            );
            assert_eq!(std::fs::read_to_string(&seen).unwrap(), expected);
        }
    }

    // T21 T22 / SPEC §9.1: admission uses the profile's selected toolkit,
    // including reports obtained through the installation registry.
    #[test]
    fn sglang_capability_admission_probes_with_the_selected_cuda_home() {
        let dir = venv(Engine::Sglang, "0.5.23");
        let runtime = tempfile::tempdir().unwrap();
        std::fs::set_permissions(runtime.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::write(runtime.path().join(PROBE_SCRIPT), "# helper\n").unwrap();
        std::fs::set_permissions(
            runtime.path().join(PROBE_SCRIPT),
            std::fs::Permissions::from_mode(0o644),
        )
        .unwrap();
        let executable = dir.path().join("bin/python3");
        let cuda_home = dir.path().join("selected-cuda");
        capyctl_config::test_support::write_executable(
            &executable,
            format!(
                "#!/bin/sh\n\
                 [ \"$1\" = '-I' ] && [ \"$2\" = '-S' ] && [ \"$3\" = '-B' ] || exit 18\n\
                 [ -z \"${{HOME+x}}${{PYTHONPATH+x}}${{LD_PRELOAD+x}}\" ] || exit 19\n\
                 if [ \"${{CUDA_HOME-unset}}\" = '{}' ]; then missing=''; \
                 else missing='\"route:/release_memory_occupation\"'; fi\n\
                 printf '%s\\n' '{{\"schema\":\"capyctl/engine-capabilities/v1\",\
                 \"engine\":\"sglang\",\"capabilities\":{{\"core\":[],\"deep_park\":['\
                 \"$missing\"'],\"metrics\":[],\"observation\":[]}}}}'\n",
                cuda_home.display()
            ),
            0o755,
        )
        .unwrap();
        let registry = InstallationRegistry::from_inventory(&Default::default());
        for (profile, toolkit) in [("without", None), ("selected", Some(cuda_home.as_path()))] {
            let report = registry
                .capabilities(
                    profile,
                    "digest",
                    Engine::Sglang,
                    &executable,
                    runtime.path(),
                    toolkit,
                )
                .unwrap();
            assert_eq!(report.available("deep_park"), Some(toolkit.is_some()));
        }
    }

    /// A llama.cpp binary in `bin` with a shared library beside it.
    fn llama_server(bin: &Path) -> PathBuf {
        std::fs::create_dir_all(bin).unwrap();
        let binary = bin.join("llama-server");
        std::fs::write(&binary, "elf").unwrap();
        std::fs::write(bin.join("libllama.so.0.6.0"), "llama").unwrap();
        std::os::unix::fs::symlink("libllama.so.0.6.0", bin.join("libllama.so.0")).unwrap();
        binary
    }

    // T42 T22 (ADR 0029 §2, ADR 0008): a bare binary's digest covers it and
    // every `lib*.so*` beside it, and nothing else in the directory; its
    // version is the library's.
    #[test]
    fn a_llama_server_digest_covers_the_libraries_beside_it() {
        let dir = tempfile::tempdir().unwrap();
        let binary = llama_server(&dir.path().join("build/bin"));
        let bin = binary.parent().unwrap();
        let measurer = InstallationMeasurer::new();
        let first = measurer.measure(Engine::Llamacpp, &binary).unwrap();
        assert_eq!(first.version, "0.6.0");
        assert_eq!(first.files, 3, "the binary, the library and its link");
        std::fs::write(bin.join("llama-bench"), "another tool").unwrap();
        std::fs::write(bin.join("libnotes.sources"), "not a library").unwrap();
        assert_eq!(
            measurer.measure(Engine::Llamacpp, &binary).unwrap(),
            first,
            "other files are not the installation"
        );
        std::fs::write(bin.join("libggml-cuda.so"), "backend").unwrap();
        let added = measurer.measure(Engine::Llamacpp, &binary).unwrap();
        assert_ne!(added.digest, first.digest, "a new backend library");
        std::fs::write(bin.join("libggml-cuda.so"), "rebuilt backend").unwrap();
        assert_ne!(
            measurer.measure(Engine::Llamacpp, &binary).unwrap().digest,
            added.digest,
            "a rebuilt library"
        );
        std::fs::write(bin.join("libllama.so.0.6.0"), "rebuilt").unwrap();
        assert_ne!(
            measurer.measure(Engine::Llamacpp, &binary).unwrap().digest,
            added.digest
        );
        // Nothing to probe: deep parking is reported missing, nothing runs.
        let report =
            probe_capabilities(Engine::Llamacpp, &binary, dir.path(), None, PROBE_TIMEOUT).unwrap();
        assert_eq!(report.available("deep_park"), Some(false));
        assert_eq!(report.missing_capabilities(), vec!["deep_park"]);
    }

    // T42 (ADR 0029 §2): for the install layout `<prefix>/bin/llama-server`,
    // `<prefix>/lib` is covered too.
    #[test]
    fn a_llama_server_digest_covers_the_install_prefix_lib() {
        let dir = tempfile::tempdir().unwrap();
        let prefix = dir.path().join("prefix");
        std::fs::create_dir_all(prefix.join("bin")).unwrap();
        let binary = prefix.join("bin/llama-server");
        std::fs::write(&binary, "elf").unwrap();
        let measurer = InstallationMeasurer::new();
        let alone = measurer.measure(Engine::Llamacpp, &binary).unwrap();
        assert_eq!((alone.files, alone.version.as_str()), (1, "unknown"));
        std::fs::create_dir_all(prefix.join("lib")).unwrap();
        std::fs::write(prefix.join("lib/libllama.so.0.6.0"), "llama").unwrap();
        let installed = measurer.measure(Engine::Llamacpp, &binary).unwrap();
        assert_eq!((installed.files, installed.version.as_str()), (2, "0.6.0"));
        assert_ne!(installed.digest, alone.digest);
        std::fs::write(prefix.join("lib/libggml-base.so.0.26.0"), "ggml").unwrap();
        assert_ne!(
            measurer.measure(Engine::Llamacpp, &binary).unwrap().digest,
            installed.digest
        );
    }

    // T49 T22 (ADR 0038 §2, ADR 0008): TensorRT-LLM's digest covers both import
    // packages of its distribution, compiled libraries included, and leaves
    // out bytecode, the top-level `examples/` and every other package; its
    // version is the dist-info's. Nothing is probed: the probe would import
    // the package, which starts MPI and CUDA, so deep parking is reported
    // missing and the interpreter never runs.
    #[test]
    fn a_tensorrt_llm_digest_covers_both_import_packages() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let marker = dir.path().join("ran");
        capyctl_config::test_support::write_executable(
            &bin.join("python3"),
            format!("#!/bin/sh\ntouch {}\n", marker.display()),
            0o755,
        )
        .unwrap();
        let executable = bin.join("trtllm-serve");
        std::fs::write(&executable, "#!/bin/sh\n").unwrap();
        let site = dir.path().join("lib/python3.12/site-packages");
        let trt = site.join("tensorrt_llm");
        std::fs::create_dir_all(trt.join("libs")).unwrap();
        std::fs::create_dir_all(trt.join("__pycache__")).unwrap();
        std::fs::write(trt.join("__init__.py"), "from ._utils import *\n").unwrap();
        std::fs::write(trt.join("libs/libtensorrt_llm.so"), "elf").unwrap();
        std::fs::write(trt.join("__pycache__/version.cpython-312.pyc"), "x").unwrap();
        let kernels = site.join("triton_kernels");
        std::fs::create_dir_all(&kernels).unwrap();
        std::fs::write(kernels.join("__init__.py"), "").unwrap();
        std::fs::create_dir_all(site.join("examples")).unwrap();
        std::fs::write(site.join("examples/quickstart.py"), "print()\n").unwrap();
        std::fs::create_dir_all(site.join("torch")).unwrap();
        std::fs::write(site.join("torch/__init__.py"), "").unwrap();
        let dist = site.join("tensorrt_llm-1.2.1.dist-info");
        std::fs::create_dir_all(&dist).unwrap();
        std::fs::write(
            dist.join("METADATA"),
            "Name: tensorrt_llm\nVersion: 1.2.1\n",
        )
        .unwrap();
        let measurer = InstallationMeasurer::new();
        let first = measurer.measure(Engine::TensorrtLlm, &executable).unwrap();
        assert_eq!(first.version, "1.2.1");
        assert_eq!(
            first.files, 3,
            "two tensorrt_llm files and one triton_kernels file"
        );
        // Bytecode, examples and other packages are not the installation.
        std::fs::write(trt.join("__pycache__/other.cpython-312.pyc"), "y").unwrap();
        std::fs::write(trt.join("_utils.pyc"), "y").unwrap();
        std::fs::write(site.join("examples/quickstart.py"), "changed\n").unwrap();
        std::fs::write(site.join("torch/__init__.py"), "changed\n").unwrap();
        assert_eq!(
            InstallationMeasurer::new()
                .measure(Engine::TensorrtLlm, &executable)
                .unwrap(),
            first
        );
        // A rebuilt library, a changed kernel and a removed package each count.
        std::fs::write(trt.join("libs/libtensorrt_llm.so"), "rebuilt").unwrap();
        let rebuilt = measurer.measure(Engine::TensorrtLlm, &executable).unwrap();
        assert_ne!(rebuilt.digest, first.digest, "a rebuilt library");
        std::fs::write(kernels.join("__init__.py"), "# patched\n").unwrap();
        let patched = measurer.measure(Engine::TensorrtLlm, &executable).unwrap();
        assert_ne!(patched.digest, rebuilt.digest, "a changed triton_kernels");
        std::fs::remove_dir_all(&kernels).unwrap();
        let without = measurer.measure(Engine::TensorrtLlm, &executable).unwrap();
        assert_ne!(without.digest, patched.digest, "triton_kernels removed");
        assert_eq!(without.files, 2);
        // A `triton_kernels` that is not a directory is refused.
        std::fs::write(&kernels, "not a package").unwrap();
        assert_eq!(
            measurer.measure(Engine::TensorrtLlm, &executable),
            Err(FingerprintError::UnsafeFile)
        );
        let runtime = tempfile::tempdir().unwrap();
        std::fs::write(runtime.path().join(PROBE_SCRIPT), "# probes\n").unwrap();
        let report = probe_capabilities(
            Engine::TensorrtLlm,
            &executable,
            runtime.path(),
            None,
            PROBE_TIMEOUT,
        )
        .unwrap();
        assert_eq!(report.missing_capabilities(), vec!["deep_park"]);
        assert!(!marker.exists(), "the interpreter ran");
    }

    /// ADR 0031 §3: a virtual environment holding the console script
    /// `bin/serve`, a dependency in `site-packages` (with a bytecode cache),
    /// and `bin/python3` linked to an interpreter outside the tree. Returns
    /// (root, executable, interpreter, dependency).
    fn custom_venv(dir: &Path) -> (PathBuf, PathBuf, PathBuf, PathBuf) {
        let root = dir.join("venv");
        let bin = root.join("bin");
        let dep = root.join("lib/python3.12/site-packages/dep");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::create_dir_all(dep.join("__pycache__")).unwrap();
        std::fs::write(root.join("pyvenv.cfg"), "home = /usr/bin\n").unwrap();
        std::fs::write(dep.join("__init__.py"), "x = 1\n").unwrap();
        std::fs::write(dep.join("__pycache__/__init__.cpython-312.pyc"), "c").unwrap();
        let outside = dir.join("python");
        std::fs::create_dir_all(&outside).unwrap();
        let interpreter = outside.join("python3.12");
        std::fs::write(&interpreter, "interpreter v1").unwrap();
        std::os::unix::fs::symlink(&interpreter, bin.join("python3")).unwrap();
        let executable = bin.join("serve");
        std::fs::write(&executable, "#!/venv/bin/python3\nimport dep\n").unwrap();
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o755)).unwrap();
        (root, executable, interpreter, dep.join("__init__.py"))
    }

    fn custom_manifest_with(environment: Option<&Path>, version: Option<&str>) -> CustomManifest {
        let mut manifest = serde_json::json!({
            "kind": "custom_engine", "schema_version": 1, "api": "decisions",
            "args": ["--host", "{host}", "--port", "{port}", "--model", "{model_dir}"],
        });
        if let Some(root) = environment {
            manifest["environment"] = root.to_string_lossy().into();
        }
        if let Some(version) = version {
            manifest["version"] = version.into();
        }
        CustomManifest::from_value(manifest).unwrap()
    }

    // T44 T21 (ADR 0031 §3): by default a custom engine's digest covers its
    // executable, every file of its virtual environment (a dependency in
    // `site-packages` included, bytecode caches left out) and the interpreter
    // `bin/python3` links to outside the tree. The version is the manifest's,
    // else `unversioned`. Nothing is executed.
    #[test]
    fn a_custom_engine_pins_its_environment_and_interpreter() {
        let dir = tempfile::tempdir().unwrap();
        let (root, executable, interpreter, dependency) = custom_venv(dir.path());
        let layout = custom_installation(&executable, None);
        assert_eq!(layout.root.as_deref(), Some(root.as_path()));
        assert!(!layout.declared_root);
        assert_eq!(
            layout.interpreter,
            Some(interpreter.canonicalize().unwrap())
        );
        let measurer = InstallationMeasurer::new();
        let manifest = custom_manifest_with(None, Some("2.2.0"));
        let measure = || {
            measurer
                .measure_profile(
                    Engine::Custom,
                    TensorfoldLine::Python,
                    &executable,
                    Some(&manifest),
                )
                .unwrap()
        };
        let first = measure();
        assert_eq!(first.version, "2.2.0");
        // executable, interpreter, and in the root: pyvenv.cfg, bin/serve,
        // the bin/python3 link and the dependency (no bytecode cache).
        assert_eq!(first.files, 6);
        assert_eq!(
            InstallationMeasurer::new()
                .measure_profile(
                    Engine::Custom,
                    TensorfoldLine::Python,
                    &executable,
                    Some(&manifest)
                )
                .unwrap(),
            first,
            "a measurer without a cache computes the same digest"
        );
        std::fs::write(
            dependency
                .parent()
                .unwrap()
                .join("__pycache__/__init__.cpython-312.pyc"),
            "rewritten",
        )
        .unwrap();
        assert_eq!(measure(), first, "a bytecode cache is not drift");
        std::fs::write(&dependency, "x = 2\n").unwrap();
        let dependency_changed = measure();
        assert_ne!(dependency_changed.digest, first.digest);
        std::fs::write(&interpreter, "interpreter v2").unwrap();
        assert_ne!(measure().digest, dependency_changed.digest);
        assert_eq!(
            measurer
                .measure_profile(
                    Engine::Custom,
                    TensorfoldLine::Python,
                    &executable,
                    Some(&custom_manifest_with(None, None))
                )
                .unwrap()
                .version,
            "unversioned"
        );
    }

    // T44 T21 (ADR 0031 §3): the manifest's `environment` replaces the
    // default root, never the executable or the interpreter: a change
    // elsewhere in the virtual environment is not drift; one under the root,
    // in the executable or in the interpreter is.
    #[test]
    fn a_manifest_environment_replaces_only_the_root() {
        let dir = tempfile::tempdir().unwrap();
        let (root, executable, interpreter, dependency) = custom_venv(dir.path());
        let package = dependency.parent().unwrap().to_path_buf();
        let manifest = custom_manifest_with(Some(&package), None);
        let layout = custom_installation(&executable, Some(&manifest));
        assert_eq!(layout.root.as_deref(), Some(package.as_path()));
        assert!(layout.declared_root);
        assert!(layout.interpreter.is_some());
        let measurer = InstallationMeasurer::new();
        let measure = || {
            measurer
                .measure_profile(
                    Engine::Custom,
                    TensorfoldLine::Python,
                    &executable,
                    Some(&manifest),
                )
                .unwrap()
                .digest
        };
        let first = measure();
        std::fs::write(root.join("pyvenv.cfg"), "home = /elsewhere\n").unwrap();
        assert_eq!(measure(), first, "outside the declared root");
        std::fs::write(&dependency, "x = 3\n").unwrap();
        let rooted = measure();
        assert_ne!(rooted, first);
        std::fs::write(&executable, "#!/venv/bin/python3\nimport other\n").unwrap();
        let executable_changed = measure();
        assert_ne!(executable_changed, rooted);
        std::fs::write(&interpreter, "interpreter v3").unwrap();
        assert_ne!(measure(), executable_changed);
    }

    // T44 T21 (ADR 0031 §3): outside a virtual environment the executable
    // alone is the installation; beyond the depth bound a root is
    // `unmeasured` (too_large), never a refusal.
    #[test]
    fn a_bare_custom_executable_is_measured_alone_and_bounds_hold() {
        let dir = tempfile::tempdir().unwrap();
        let executable = dir.path().join("serve");
        std::fs::write(&executable, "#!/bin/sh\n").unwrap();
        std::fs::write(dir.path().join("neighbour"), "not the installation").unwrap();
        let manifest = custom_manifest_with(None, None);
        let alone = InstallationMeasurer::new()
            .measure_profile(
                Engine::Custom,
                TensorfoldLine::Python,
                &executable,
                Some(&manifest),
            )
            .unwrap();
        assert_eq!(alone.files, 1);
        assert_eq!(custom_installation(&executable, Some(&manifest)).root, None);
        let mut deep = dir.path().join("deep");
        for level in 0..=MAX_DEPTH + 1 {
            deep = deep.join(format!("d{level}"));
        }
        std::fs::create_dir_all(&deep).unwrap();
        std::fs::write(deep.join("f"), "x").unwrap();
        let bounded = custom_manifest_with(Some(&dir.path().join("deep")), None);
        assert_eq!(
            InstallationMeasurer::new().measure_profile(
                Engine::Custom,
                TensorfoldLine::Python,
                &executable,
                Some(&bounded)
            ),
            Err(FingerprintError::TooLarge)
        );
        let registered = registration(
            &InstallationMeasurer::new(),
            Some(Engine::Custom),
            TensorfoldLine::Python,
            &executable,
            Some(&capyctl_config::custom::CustomProfile::new(bounded)),
        );
        assert_eq!(registered.state, "unmeasured");
    }

    // T44 T21 T22 (ADR 0031 §3): a custom profile registers with its
    // manifest read from the profile; a launch measures with the manifest
    // the published document carries. A changed dependency is drift: flagged
    // under `warn`, refused `installation_drift` only under `refuse`.
    #[test]
    fn custom_engine_drift_warns_and_refuses_only_under_refuse() {
        let dir = tempfile::tempdir().unwrap();
        let (_, executable, _, dependency) = custom_venv(dir.path());
        let package = dependency.parent().unwrap().to_path_buf();
        let custom = capyctl_config::custom::CustomProfile::new(custom_manifest_with(
            Some(&package),
            Some("1.0"),
        ));
        let profile =
            serde_json::json!({"engine": "custom", "executable": executable, "custom": custom});
        let mut status = capyctl_protocol::pb::RuntimeProfileStatus {
            name: "serve".into(),
            ..Default::default()
        };
        register_profile(&InstallationMeasurer::new(), &profile, &mut status);
        assert_eq!(status.installation_state, "measured");
        assert_eq!(status.installation_version, "1.0");
        let registered = status.installation_digest.clone();
        let registry =
            InstallationRegistry::from_inventory(&capyctl_protocol::pb::ReportInventory {
                profiles: vec![status.clone()],
                approved_host_config_json:
                    serde_json::json!({"runtime_profiles": {"serve": profile}}).to_string(),
                ..Default::default()
            });
        assert_eq!(
            registry.verify(
                "serve",
                Engine::Custom,
                &executable,
                InstallationDrift::Refuse
            ),
            Ok(registered.clone()),
            "measured with the profile's own root"
        );
        std::fs::write(&dependency, "x = 9\n").unwrap();
        let observed = registry
            .verify(
                "serve",
                Engine::Custom,
                &executable,
                InstallationDrift::Warn,
            )
            .unwrap();
        assert_ne!(observed, registered);
        let mut profiles = vec![status];
        registry.overlay(&mut profiles);
        assert_eq!(profiles[0].installation_state, "drifted");
        assert_eq!(
            registry.verify(
                "serve",
                Engine::Custom,
                &executable,
                InstallationDrift::Refuse
            ),
            Err("installation_drift")
        );
        // Without its manifest a custom profile is unmeasured, never drift.
        let mut bare = capyctl_protocol::pb::RuntimeProfileStatus::default();
        register_profile(
            &InstallationMeasurer::new(),
            &serde_json::json!({"engine": "custom", "executable": executable}),
            &mut bare,
        );
        assert_eq!(bare.installation_state, "unmeasured");
    }

    // T44 T21 T22 (ADR 0031 §3, §8): a custom profile's pinned installation
    // digest (the one the operator approved) is the registered baseline,
    // never the fresh measurement. An equal measurement is `measured`; one
    // that differs, or none, is `drifted` from registration on, warned under
    // `warn` and refused `installation_drift` under `refuse`, until a launch
    // measures the pinned digest again.
    #[test]
    fn a_pinned_installation_digest_is_the_baseline_and_never_adopted() {
        let dir = tempfile::tempdir().unwrap();
        let (_, executable, _, dependency) = custom_venv(dir.path());
        let manifest = custom_manifest_with(None, Some("1.0"));
        let approved = InstallationMeasurer::new()
            .measure_profile(
                Engine::Custom,
                TensorfoldLine::Python,
                &executable,
                Some(&manifest),
            )
            .unwrap()
            .digest;
        let mut custom = capyctl_config::custom::CustomProfile::new(manifest);
        custom.installation_digest = Some(approved.clone());
        let profile =
            serde_json::json!({"engine": "custom", "executable": executable, "custom": custom});
        let register = |profile: &serde_json::Value| {
            let mut status = capyctl_protocol::pb::RuntimeProfileStatus {
                name: "serve".into(),
                ..Default::default()
            };
            register_profile(&InstallationMeasurer::new(), profile, &mut status);
            let registry =
                InstallationRegistry::from_inventory(&capyctl_protocol::pb::ReportInventory {
                    profiles: vec![status.clone()],
                    approved_host_config_json:
                        serde_json::json!({"runtime_profiles": {"serve": profile}}).to_string(),
                    ..Default::default()
                });
            (status, registry)
        };
        let verify = |registry: &InstallationRegistry, executable: &Path, policy| {
            registry.verify("serve", Engine::Custom, executable, policy)
        };

        // Measured as approved: `measured`, the pinned digest registered.
        let (status, registry) = register(&profile);
        assert_eq!(status.installation_state, "measured");
        assert_eq!(status.installation_digest, approved);
        assert_eq!(status.installation_version, "1.0");
        assert!(status.installation_observed_digest.is_empty());
        assert_eq!(registry.registered("serve"), Some(approved.as_str()));
        assert_eq!(registry.drifted("serve"), None);
        assert_eq!(
            verify(&registry, &executable, InstallationDrift::Refuse),
            Ok(approved.clone())
        );

        // Changed between approval and registration: never adopted.
        std::fs::write(&dependency, "x = 2\n").unwrap();
        let (status, registry) = register(&profile);
        assert_eq!(status.installation_state, "drifted");
        assert_eq!(
            status.installation_digest, approved,
            "the pinned digest, not the fresh measurement"
        );
        let changed = status.installation_observed_digest.clone();
        assert!(changed.starts_with(DIGEST_PREFIX));
        assert_ne!(changed, approved);
        assert_eq!(registry.registered("serve"), Some(approved.as_str()));
        assert_eq!(registry.drifted("serve"), Some(changed.clone()));
        let mut profiles = vec![status.clone()];
        registry.overlay(&mut profiles);
        assert_eq!(profiles[0].installation_state, "drifted");
        assert_eq!(profiles[0].installation_observed_digest, changed);
        assert_eq!(
            verify(&registry, &executable, InstallationDrift::Warn),
            Ok(changed.clone()),
            "warned, launched"
        );
        assert_eq!(
            verify(&registry, &executable, InstallationDrift::Refuse),
            Err("installation_drift")
        );
        // Measured as pinned again, the drift clears.
        std::fs::write(&dependency, "x = 1\n").unwrap();
        assert_eq!(
            verify(&registry, &executable, InstallationDrift::Refuse),
            Ok(approved.clone())
        );
        registry.overlay(&mut profiles);
        assert_eq!(profiles[0].installation_state, "measured");
        assert!(profiles[0].installation_observed_digest.is_empty());

        // Not measurable at registration: `drifted`, observed `unmeasured`.
        let gone = dir.path().join("gone");
        let mut missing = profile.clone();
        missing["executable"] = gone.to_string_lossy().into_owned().into();
        let (status, registry) = register(&missing);
        assert_eq!(status.installation_state, "drifted");
        assert_eq!(status.installation_digest, approved);
        assert_eq!(status.installation_observed_digest, UNMEASURED);
        assert_eq!(
            verify(&registry, &gone, InstallationDrift::Warn),
            Ok(String::new())
        );
        assert_eq!(
            verify(&registry, &gone, InstallationDrift::Refuse),
            Err("installation_drift")
        );

        // Built-in engines and unpinned custom profiles keep today's rule.
        let mut unpinned = profile.clone();
        unpinned["custom"]
            .as_object_mut()
            .unwrap()
            .remove("installation_digest");
        let (status, _) = register(&unpinned);
        assert_eq!(status.installation_state, "measured");
        assert_eq!(status.installation_digest, approved);
    }
}
