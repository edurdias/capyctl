//! ADR 0018 §2, amendment A4: engine registration writes `engines.yaml`
//! in the role's state directory, and (ADR 0031 amendment A1)
//! `custom-engines.yaml` beside it. The role document is never rewritten;
//! the role merges them at load, and a profile name declared twice is refused. Writes
//! hold `engines.yaml.lock` (one lock for both files, amendment A1), go
//! through a temporary file, sync and rename, and
//! record the revision on the first line (a comment the parser ignores).
use crate::effective::InstallationDrift;
use crate::engine_policy::Engine;
use crate::tensorfold_native::{NativeRegistration, TensorfoldLine};
use crate::{parse_strict, ConfigError, ConfigErrorCode, ConfigKind};
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::Write as _;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

pub const ENGINES_FILE: &str = "engines.yaml";
pub const REVISION_HEADER: &str = "# capyctl-document-revision: ";
/// The largest host document a publication carries
/// (`capyctl_store::host_publication`, `config_json.len() > 32768` is refused).
pub const MAX_PUBLISHED_BYTES: usize = 32 * 1024;

fn io(path: &Path, error: impl std::fmt::Display) -> ConfigError {
    ConfigError::new(
        ConfigErrorCode::Io,
        path.display().to_string(),
        error.to_string(),
    )
}

/// ADR 0018 amendment A4 / SPEC §15.1: the single engines-file resolver.
pub fn engines_path(state_dir: &Path) -> PathBuf {
    state_dir.join(ENGINES_FILE)
}

/// The pre-A4 location, used only for one-time migration.
pub fn legacy_engines_path(
    role_document: Option<&Path>,
    config_home: Option<&Path>,
) -> Option<PathBuf> {
    match role_document {
        Some(document) => Some(
            document
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or(Path::new("."))
                .join(ENGINES_FILE),
        ),
        None => config_home.map(|home| home.join("capyctl").join(ENGINES_FILE)),
    }
}

/// ADR 0031 amendment A1 (2026-10-21): custom engines' profiles live in their
/// own capyctl-owned file beside engines.yaml, which no release before 0.1.6
/// reads, so engines.yaml keeps the shape those releases parse strictly.
pub const CUSTOM_ENGINES_FILE: &str = "custom-engines.yaml";

/// `dir/engines.yaml` → `dir/custom-engines.yaml`.
pub fn custom_engines_beside(engines: &Path) -> PathBuf {
    engines.with_file_name(CUSTOM_ENGINES_FILE)
}

/// `$XDG_CONFIG_HOME`, else `$HOME/.config` (absolute paths only).
pub fn config_home(env: &dyn Fn(&str) -> Option<String>) -> Option<PathBuf> {
    env("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| {
            env("HOME")
                .map(|h| PathBuf::from(h).join(".config"))
                .filter(|p| p.is_absolute())
        })
}

/// ADR 0018 §2: the revision on the first line, or 0.
pub fn revision_of(text: &str) -> u64 {
    text.lines()
        .next()
        .and_then(|line| line.strip_prefix(REVISION_HEADER))
        .and_then(|n| n.trim().parse().ok())
        .unwrap_or(0)
}

/// The registered profiles of one role.
#[derive(Debug, Clone, PartialEq)]
pub struct EnginesFile {
    pub path: PathBuf,
    /// 0 when the file does not exist yet.
    pub revision: u64,
    pub profiles: Map<String, Value>,
}

impl EnginesFile {
    /// A missing file is an empty one at revision 0.
    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        match fs::read_to_string(path) {
            Ok(text) => Self::parse(path, &text),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self {
                path: path.to_path_buf(),
                revision: 0,
                profiles: Map::new(),
            }),
            Err(e) => Err(io(path, e)),
        }
    }

    /// SPEC §15.3: strict, like every role document. ADR 0031 amendment A1:
    /// engines.yaml keeps 0.1.5's profile shape and holds no custom engine;
    /// custom-engines.yaml holds nothing else.
    pub fn parse(path: &Path, text: &str) -> Result<Self, ConfigError> {
        Self::parse_as(kind_of(path), path, text)
    }

    /// [`Self::parse`] as `kind` ([`ConfigKind::Engines`] or
    /// [`ConfigKind::CustomEngines`]) whatever the file is named, for
    /// `capyctl validate`.
    pub fn parse_as(kind: ConfigKind, path: &Path, text: &str) -> Result<Self, ConfigError> {
        let value = parse_strict(kind, text)?;
        let profiles = value["runtime_profiles"]
            .as_object()
            .cloned()
            .unwrap_or_default();
        for (name, profile) in &profiles {
            let custom = profile["engine"].as_str() == Some(Engine::Custom.name());
            if custom != (kind == ConfigKind::CustomEngines) {
                return Err(ConfigError::new(
                    ConfigErrorCode::UnsupportedCombination,
                    format!("runtime_profiles.{name}.engine"),
                    if custom {
                        format!("a custom engine's profile belongs in {CUSTOM_ENGINES_FILE}, not {ENGINES_FILE}")
                    } else {
                        format!(
                            "{CUSTOM_ENGINES_FILE} holds custom engines only (`engine: custom`)"
                        )
                    },
                ));
            }
        }
        Ok(Self {
            path: path.to_path_buf(),
            revision: revision_of(text),
            profiles,
        })
    }

    /// Runnable profiles and skipped unknown or release-held-out engine kinds
    /// (SPEC R01/T49, ADR 0018 amendment A3, ADR 0038 amendment).
    /// Missing or non-string engine values remain subject to validation.
    /// Writers retain every profile on disk.
    pub fn runnable(&self) -> (Map<String, Value>, Vec<UnknownEngineProfile>) {
        let mut runnable = Map::new();
        let mut skipped = Vec::new();
        for (name, profile) in &self.profiles {
            match unavailable_engine(profile) {
                Some(kind) => skipped.push(UnknownEngineProfile {
                    profile: name.clone(),
                    engine: kind.to_owned(),
                }),
                _ => {
                    runnable.insert(name.clone(), profile.clone());
                }
            }
        }
        (runnable, skipped)
    }

    /// JSON-shaped YAML, as `capyctl init` writes, under the revision line.
    pub fn render(&self, revision: u64) -> String {
        let body = serde_json::json!({"schema_version": 1, "kind": self.kind().as_str(), "runtime_profiles": self.profiles});
        format!(
            "{REVISION_HEADER}{revision}\n# Written by `capyctl engine add` and `remove`. The role merges it with its own document.\n{}\n",
            serde_json::to_string_pretty(&body).expect("profiles always encode")
        )
    }

    /// ADR 0031 amendment A1: which of the two capyctl-owned files this is,
    /// by its name: `custom-engines.yaml` holds custom engines' profiles,
    /// any other name (`engines.yaml`) every other kind.
    pub fn kind(&self) -> ConfigKind {
        kind_of(&self.path)
    }

    /// The other file of the pair, in the same directory.
    pub fn sibling(&self) -> PathBuf {
        match self.kind() {
            ConfigKind::CustomEngines => self.path.with_file_name(ENGINES_FILE),
            _ => custom_engines_beside(&self.path),
        }
    }

    /// ADR 0018 §2, ADR 0031 amendment A1: the registered profiles a role
    /// reads: `engines` (engines.yaml) and the custom-engines.yaml beside it,
    /// as one file at engines.yaml's path and revision. A name in both is
    /// refused.
    pub fn load_with_custom(engines: &Path) -> Result<Self, ConfigError> {
        let mut file = Self::load(engines)?;
        let custom = Self::load(&custom_engines_beside(engines))?;
        for (name, profile) in custom.profiles {
            if file.profiles.contains_key(&name) {
                return Err(ConfigError::new(
                    ConfigErrorCode::UnsupportedCombination,
                    format!("runtime_profiles.{name}"),
                    format!(
                        "profile {name} is registered in both {} and {}; remove one",
                        engines.display(),
                        custom.path.display()
                    ),
                ));
            }
            file.profiles.insert(name, profile);
        }
        Ok(file)
    }
}

fn kind_of(path: &Path) -> ConfigKind {
    match path.file_name() {
        Some(name) if name == CUSTOM_ENGINES_FILE => ConfigKind::CustomEngines,
        _ => ConfigKind::Engines,
    }
}

/// ADR 0018 amendment A3, SPEC R01/T49, ADR 0038 amendment: a profile whose
/// engine is unknown or held out. Runtime documents skip it; a deployment
/// naming it fails as any unpublished profile does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnknownEngineProfile {
    pub profile: String,
    pub engine: String,
}

impl UnknownEngineProfile {
    /// The start-up warning that names the skipped profile and its kind.
    pub fn warning(&self, engines: &Path) -> String {
        // SPEC R01/T49, ADR 0038: distinguish the known release holdout from
        // an unknown kind while retaining the named removal instruction.
        if Engine::from_name(&self.engine) == Some(Engine::TensorrtLlm) {
            return format!(
                "warning: {}: profile {} is skipped and not published \
                 (engine_unavailable_in_release:tensorrt_llm); TensorRT-LLM is \
                 not supported by CapyCTL; use another engine; run `capyctl engine remove {}`",
                engines.display(),
                self.profile,
                self.profile
            );
        }
        format!(
            "warning: {}: profile {} uses engine `{}`, which this capyctl release does not support; \
             it is skipped and not published. Upgrade capyctl to use it, or run `capyctl engine remove {}`",
            engines.display(),
            self.profile,
            self.engine,
            self.profile
        )
    }
}

fn available_in_release(engine: Engine) -> bool {
    engine != Engine::TensorrtLlm
}

fn unavailable_engine(profile: &Value) -> Option<&str> {
    let kind = profile["engine"].as_str()?;
    match Engine::from_name(kind) {
        Some(engine) if available_in_release(engine) => None,
        _ => Some(kind),
    }
}

/// SPEC R01/T49, ADR 0038 amendment, ADR 0018 amendment A3: filter an
/// in-memory runtime/publication document, retaining names for warnings.
/// Source files and low-level normalization remain unchanged; malformed
/// known profiles remain subject to the usual validation.
pub fn filter_runtime_profiles(document: &mut Value) -> Vec<UnknownEngineProfile> {
    let mut skipped = Vec::new();
    if let Some(profiles) = document
        .get_mut("runtime_profiles")
        .and_then(Value::as_object_mut)
    {
        profiles.retain(|name, profile| match unavailable_engine(profile) {
            Some(kind) => {
                skipped.push(UnknownEngineProfile {
                    profile: name.clone(),
                    engine: kind.to_owned(),
                });
                false
            }
            None => true,
        });
    }
    skipped
}

/// Refuse a held-out engine without touching its installation.
pub fn check_release_availability(engine: Engine) -> Result<(), ConfigError> {
    // SPEC R01/T49, ADR 0038 amendment, owner decision 2026-11-11:
    // single-process iteration statistics cannot prove the KV pool ready.
    if !available_in_release(engine) {
        return Err(ConfigError::new(
            ConfigErrorCode::EngineUnavailableInRelease,
            "engine",
            "TensorRT-LLM is not supported by CapyCTL; use another engine",
        ));
    }
    Ok(())
}

/// ADR 0018 §2: `document` (a host document) with `engines`' profiles added.
/// A profile name the host document already declares is refused. Unknown
/// and held-out kinds are left out (ADR 0018 amendment A3, ADR 0038).
pub fn merge_into_host(document: &mut Value, engines: &EnginesFile) -> Result<(), ConfigError> {
    if engines.profiles.is_empty() {
        return Ok(());
    }
    let declared = document
        .as_object_mut()
        .ok_or_else(|| {
            ConfigError::new(ConfigErrorCode::UnsupportedCombination, "", "not a mapping")
        })?
        .entry("runtime_profiles")
        .or_insert_with(|| Value::Object(Map::new()));
    let declared = declared.as_object_mut().ok_or_else(|| {
        ConfigError::new(
            ConfigErrorCode::UnsupportedCombination,
            "runtime_profiles",
            "must be a mapping",
        )
    })?;
    for (name, profile) in &engines.runnable().0 {
        if declared.contains_key(name) {
            return Err(ConfigError::new(
                ConfigErrorCode::UnsupportedCombination,
                format!("runtime_profiles.{name}"),
                format!(
                    "profile {name} is declared in both the role document and {}; remove one",
                    engines.path.display()
                ),
            ));
        }
        declared.insert(name.clone(), profile.clone());
    }
    Ok(())
}

/// An exclusive advisory lock (`flock`) on `engines.yaml.lock` for one
/// read-modify-write of either file of the pair. Dropping it releases the
/// lock.
///
/// ADR 0031 amendment A1: a profile name lives in one of the two files, and
/// both files count together toward the size bound, so both checks read the
/// other file. One lock guards the pair — whichever file is written, the
/// lock is `engines.yaml.lock` beside it — so a normal and a custom add (or
/// a remove from either file) are serialized against each other and the
/// sibling read under the lock is current.
pub struct EnginesLock {
    _file: File,
    /// The engines.yaml of the pair this lock guards.
    path: PathBuf,
    /// Who owns an engines file this write creates (`None`: the writer).
    owner: Option<(u32, u32)>,
}

/// The engines.yaml of the pair `path` (either file) belongs to.
fn pair_of(path: &Path) -> PathBuf {
    path.with_file_name(ENGINES_FILE)
}

pub fn lock_engines(path: &Path) -> Result<EnginesLock, ConfigError> {
    lock_engines_for(path, None)
}

/// As [`lock_engines`], naming who owns what this write creates. ADR 0018
/// §2, amendment A4: under sudo the file and lock belong to the state
/// directory's service user, mode 0600. An existing file keeps its owner
/// and mode (see [`write_engines`]).
pub fn lock_engines_for(
    path: &Path,
    owner: Option<(u32, u32)>,
) -> Result<EnginesLock, ConfigError> {
    if let Some(dir) = path.parent() {
        use std::os::unix::fs::DirBuilderExt;
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
            .map_err(|e| io(dir, e))?;
    }
    // ADR 0031 amendment A1: one lock for engines.yaml and custom-engines.yaml.
    let pair = pair_of(path);
    let lock = PathBuf::from(format!("{}.lock", pair.display()));
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&lock)
        .map_err(|e| io(&lock, e))?;
    refuse_hardlink(&lock, &file, owner)?;
    if let Some(owner) = owner {
        give(&file, owner).map_err(|e| io(&lock, e))?;
    }
    file.lock().map_err(|e| io(&lock, e))?;
    Ok(EnginesLock {
        _file: file,
        path: pair,
        owner,
    })
}

/// ADR 0018 §2 hardening (2026-09-25): before any `fchown`, refuse a path
/// that opened to anything but a regular file with exactly one link, owned
/// by root or by the state-dir owner this write is for. Without this check,
/// a hard link planted at `engines.yaml` or `engines.yaml.lock` before the
/// CLI runs as root would make root's `fchown` change that other file's
/// ownership too (they share one inode) — the check runs on the already
/// opened, `O_NOFOLLOW`-opened file descriptor, so there is no gap between
/// checking and using it.
fn refuse_hardlink(path: &Path, file: &File, owner: Option<(u32, u32)>) -> Result<(), ConfigError> {
    use std::os::unix::fs::MetadataExt;
    let meta = file.metadata().map_err(|e| io(path, e))?;
    // SAFETY: geteuid has no preconditions and cannot fail.
    let allowed_uid = owner.map_or_else(|| unsafe { libc::geteuid() }, |(uid, _)| uid);
    if !meta.is_file() || meta.nlink() != 1 || (meta.uid() != 0 && meta.uid() != allowed_uid) {
        return Err(ConfigError::new(
            ConfigErrorCode::Io,
            path.display().to_string(),
            format!(
                "refusing to use {}: expected a regular file with one link, owned by root or uid {allowed_uid}; found {} link(s) owned by uid {}",
                path.display(),
                meta.nlink(),
                meta.uid()
            ),
        ));
    }
    Ok(())
}

/// `fchown` `file` to `(uid, gid)` unless it already has them (only root may
/// give a file away; a writer that already owns it changes nothing).
fn give(file: &File, (uid, gid): (u32, u32)) -> std::io::Result<()> {
    use std::os::unix::fs::MetadataExt;
    let meta = file.metadata()?;
    if (meta.uid(), meta.gid()) == (uid, gid) {
        return Ok(());
    }
    std::os::unix::fs::fchown(file, Some(uid), Some(gid))
}

/// ADR 0018 amendment A4: bring both legacy files into the state directory
/// while holding the same lock as writers, returning one notice per copy for
/// the role log. The old file is copied, never moved or removed: it may be
/// shared by another role with another state directory, or still read by an
/// older release, and under the system units its directory is read-only to
/// the service. The private, state-owned copy is authoritative from then on.
pub fn migrate_engines(lock: &EnginesLock, legacy: &Path) -> Result<Vec<String>, ConfigError> {
    use std::os::unix::fs::MetadataExt;
    let mut notices = Vec::new();
    for old in [legacy.to_path_buf(), custom_engines_beside(legacy)] {
        let destination = if old.file_name() == Some(std::ffi::OsStr::new(CUSTOM_ENGINES_FILE)) {
            custom_engines_beside(&lock.path)
        } else {
            lock.path.clone()
        };
        if old == destination {
            continue;
        }
        match fs::symlink_metadata(&old) {
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(io(&old, e)),
        }
        if destination.try_exists().map_err(|e| io(&destination, e))? {
            continue;
        }
        let mut source = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&old)
            .map_err(|e| io(&old, e))?;
        refuse_hardlink(&old, &source, lock.owner)?;
        let directory = destination.parent().expect("engines path has a parent");
        let state_owner = fs::metadata(directory).map_err(|e| io(directory, e))?;
        let mut temporary =
            tempfile::NamedTempFile::new_in(directory).map_err(|e| io(directory, e))?;
        std::io::copy(&mut source, &mut temporary).map_err(|e| io(&old, e))?;
        let file = temporary.as_file();
        file.set_permissions(fs::Permissions::from_mode(0o600))
            .map_err(|e| io(temporary.path(), e))?;
        give(file, (state_owner.uid(), state_owner.gid())).map_err(|e| io(temporary.path(), e))?;
        file.sync_all().map_err(|e| io(temporary.path(), e))?;
        temporary
            .persist(&destination)
            .map_err(|e| io(&destination, e.error))?;
        File::open(directory)
            .and_then(|d| d.sync_all())
            .map_err(|e| io(directory, e))?;
        notices.push(format!(
            "copied {} to {}; this role reads only the copy from now on, and the old file can be deleted once nothing else uses it",
            old.display(),
            destination.display()
        ));
    }
    Ok(notices)
}

/// ADR 0018 §2: write `file` under `lock` at the next revision and return it.
/// The revision is read again under the lock. With `host_document`, a name
/// the host document declares is refused and the merged document must fit a
/// publication. Nothing is written when a check fails.
pub fn write_engines(
    file: &EnginesFile,
    lock: &EnginesLock,
    host_document: Option<&Value>,
) -> Result<u64, ConfigError> {
    if lock.path != pair_of(&file.path) {
        return Err(ConfigError::new(
            ConfigErrorCode::UnsupportedCombination,
            file.path.display().to_string(),
            "the lock names another file",
        ));
    }
    if let Some(host) = host_document {
        let mut merged = host.clone();
        merge_into_host(&mut merged, file)?;
        // ADR 0031 amendment A1: the publication carries both files.
        merge_into_host(&mut merged, &EnginesFile::load(&file.sibling())?)?;
        // Refuse an engine-add result the host could not publish, before
        // committing either engine file or attempting a live update.
        if merged["kind"].as_str() == Some("host") {
            crate::remote_roles::HostConfig::parse(&merged.to_string())?;
        }
        let published = merged.to_string().len();
        if published > MAX_PUBLISHED_BYTES {
            return Err(ConfigError::new(
                ConfigErrorCode::UnsupportedCombination,
                file.path.display().to_string(),
                format!("the host document with these engines would be {published} bytes; a publication carries at most {MAX_PUBLISHED_BYTES} (32768)"),
            ));
        }
    }
    // ADR 0031 amendment A1: one profile name in one of the two files.
    let sibling = EnginesFile::load(&file.sibling())?;
    if let Some(name) = file
        .profiles
        .keys()
        .find(|name| sibling.profiles.contains_key(*name))
    {
        return Err(ConfigError::new(
            ConfigErrorCode::UnsupportedCombination,
            format!("runtime_profiles.{name}"),
            format!(
                "profile {name} is already registered in {}; remove it first",
                sibling.path.display()
            ),
        ));
    }
    let current = EnginesFile::load(&file.path)?;
    let revision = current.revision + 1;
    let text = file.render(revision);
    // SPEC §15.3: validate before side effects.
    EnginesFile::parse(&file.path, &text)?;
    let dir = file
        .path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    // review decision C1: a rewrite keeps the file's owner and mode (the
    // role reads it as its service user; the CLI may be running as root); a
    // new file goes to the lock's named owner, mode 0600.
    //
    // ADR 0018 §2 hardening: opened with `O_NOFOLLOW` (a symlink here makes
    // the open fail with ELOOP; the rename below replaces the link itself
    // rather than following it, so that case still just writes a fresh
    // file) and refused if it is a hard link to something else — otherwise
    // that file's owner would be copied onto the new engines.yaml.
    let (owner, mode) = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&file.path)
    {
        Ok(existing) => {
            refuse_hardlink(&file.path, &existing, lock.owner)?;
            use std::os::unix::fs::MetadataExt;
            let meta = existing.metadata().map_err(|e| io(&file.path, e))?;
            (Some((meta.uid(), meta.gid())), meta.mode() & 0o777)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => (lock.owner, 0o600),
        Err(e) if e.raw_os_error() == Some(libc::ELOOP) => (lock.owner, 0o600),
        Err(e) => return Err(io(&file.path, e)),
    };
    let mut tmp = tempfile::NamedTempFile::new_in(dir).map_err(|e| io(dir, e))?;
    tmp.write_all(text.as_bytes())
        .map_err(|e| io(tmp.path(), e))?;
    if let Some(owner) = owner {
        give(tmp.as_file(), owner).map_err(|e| io(tmp.path(), e))?;
    }
    fs::set_permissions(tmp.path(), fs::Permissions::from_mode(mode))
        .map_err(|e| io(tmp.path(), e))?;
    tmp.as_file().sync_all().map_err(|e| io(tmp.path(), e))?;
    tmp.persist(&file.path)
        .map_err(|e| io(&file.path, e.error))?;
    File::open(dir)
        .and_then(|d| d.sync_all())
        .map_err(|e| io(dir, e))?;
    Ok(revision)
}

/// ADR 0018 §1: the versions the live matrix qualifies. Any other version is
/// shown `custom`; nothing is written for it.
pub const VERIFIED: &[(Engine, &str)] = &[
    (Engine::Vllm, "0.29.0"),
    (Engine::Vllm, "0.30.0"),
    // ADR 0018 §1 (owner decision 2026-10-14).
    (Engine::Vllm, "0.31.0"),
    // ADR 0018 §1 (owner decision 2026-10-21): qualified live on host A for
    // chat, deep park included; decisions stay refused (ADR 0030 §6).
    (Engine::Vllm, "0.32.0"),
    (Engine::Sglang, "0.5.20"),
    (Engine::Sglang, "0.5.21"),
    // ADR 0018 amendment A5: f2-current-status.md, 2026-10-20
    // "Containers run live" (chat/deep park), 2026-10-17 "SGLang 0.5.22
    // launches" (decisions); release-notes-0.1.5 and -0.1.9 corroborate.
    (Engine::Sglang, "0.5.22"),
    // ADR 0023 §1.
    (Engine::Tensorfold, "0.6.0"),
    (Engine::Tensorfold, "0.6.1"),
    (Engine::Tensorfold, "0.6.2"),
    (Engine::Tensorfold, "0.6.3"),
    (Engine::Tensorfold, "0.6.5"),
    // ADR 0023 §1 (owner decision 2026-10-14): 0.6.6 differs from 0.6.5 only by
    // `--name-priority`.
    (Engine::Tensorfold, "0.6.6"),
];

/// ADR 0018 §1: whether `version` is in the verified set. ADR 0029 §2: a
/// llama.cpp version is its `build_fingerprint` (`<v>+<commit>`, or `<v>`
/// alone), read as the release it counts as, so `0.6.0-dev+d812350` is 0.6.0.
pub fn is_verified(engine: Engine, version: &str) -> bool {
    is_verified_in(VERIFIED, engine, version)
}

/// [`is_verified`] against `table` (a test states its own verified set).
pub fn is_verified_in(table: &[(Engine, &str)], engine: Engine, version: &str) -> bool {
    let release = match engine {
        Engine::Llamacpp => match crate::llamacpp::LlamacppBuild::from_fingerprint(version) {
            Some(build) => build.release().to_owned(),
            None => return false,
        },
        Engine::Vllm | Engine::Sglang | Engine::Tensorfold => version.to_owned(),
        // ADR 0038 §2: a TensorRT-LLM version alone is never verified; its
        // entries name the torch build beside it ([`is_verified_with_torch`]).
        Engine::TensorrtLlm => return false,
        // ADR 0031 §1: no custom engine is ever in the verified set.
        Engine::Custom => return false,
    };
    table.iter().any(|(e, v)| *e == engine && *v == release)
}

/// ADR 0018 §1, ADR 0039 §3: whether `version` is certified for `engine` on
/// `line`. TensorFold's native line has its own set
/// ([`crate::tensorfold_native::is_certified`], each version once its live
/// rows pass); every other profile (`line` is `python` for them) reads
/// [`is_verified`]. One helper for `engine add`, `engine list` and `engine
/// detect`, so a native 1.x version is never read against the 0.6 set.
pub fn is_verified_line(engine: Engine, line: TensorfoldLine, version: &str) -> bool {
    if engine == Engine::Tensorfold && line.is_native() {
        return crate::tensorfold_native::is_certified(version);
    }
    is_verified(engine, version)
}

/// ADR 0039 §1: a profile document's TensorFold line (`line: native`, else
/// the Python line, which every other engine has too).
pub fn profile_line(profile: &Value) -> TensorfoldLine {
    match (profile["engine"].as_str(), profile["line"].as_str()) {
        (Some("tensorfold"), Some("native")) => TensorfoldLine::Native,
        _ => TensorfoldLine::Python,
    }
}

/// ADR 0039 §2: the TensorFold line an executable is on, from its file name:
/// `tensorfold-native` is the native release's binary (resolution names no
/// other), anything else (`<venv>/bin/tensorfold`) the Python line, as is
/// every other engine. The role's own installation (`local_engine`,
/// `--tensorfold-bin`, `CAPYCTL_TENSORFOLD_BIN`) takes its line from this.
pub fn executable_line(engine: Engine, executable: &Path) -> TensorfoldLine {
    if engine == Engine::Tensorfold
        && executable
            .file_name()
            .is_some_and(|name| name == crate::tensorfold_native::EXECUTABLE)
    {
        TensorfoldLine::Native
    } else {
        TensorfoldLine::Python
    }
}

/// ADR 0038 §2: TensorRT-LLM's verified set, each entry the checked
/// `tensorrt_llm` version and the `torch` build beside it. Empty until the
/// live rows pass: TR1–TR11 for 1.2.1 (with `2.9.1+cu130`), TR1a–TR11a for
/// the 1.3 pre-release and TR1b–TR11b for 1.4.0rc1, each with the torch build
/// its TR1 row records. Until then every version lists `custom` and runs as
/// an uncertified custom setup; none is refused for being uncertified (owner
/// decision 2026-10-27, question 7).
pub const TENSORRT_LLM_VERIFIED: &[(&str, &str)] = &[];

/// ADR 0018 §1, ADR 0038 §2: whether `version` is verified, with, for
/// TensorRT-LLM, the `torch` build its environment holds: a qualified
/// version beside another torch build (or none recorded) is uncertified.
/// For every other engine `torch` is ignored and this is [`is_verified`].
pub fn is_verified_with_torch(engine: Engine, version: &str, torch: Option<&str>) -> bool {
    is_verified_with_torch_in(TENSORRT_LLM_VERIFIED, engine, version, torch)
}

/// [`is_verified_with_torch`] against `tensorrt_llm` (a test states its own
/// TensorRT-LLM entries).
pub fn is_verified_with_torch_in(
    tensorrt_llm: &[(&str, &str)],
    engine: Engine,
    version: &str,
    torch: Option<&str>,
) -> bool {
    match engine {
        Engine::TensorrtLlm => torch.is_some_and(|torch| {
            tensorrt_llm
                .iter()
                .any(|(v, t)| *v == version && *t == torch)
        }),
        _ => is_verified(engine, version),
    }
}

/// ADR 0018 §1: whether a profile's version is verified, by its kind's own
/// rule: TensorFold's native line against its certified set (ADR 0039 §3),
/// TensorRT-LLM beside the `torch` build it records (ADR 0038 §2), every
/// other engine against [`is_verified`].
pub fn is_verified_profile(
    engine: Engine,
    line: TensorfoldLine,
    version: &str,
    torch: Option<&str>,
) -> bool {
    match engine {
        Engine::TensorrtLlm => is_verified_with_torch(engine, version, torch),
        _ => is_verified_line(engine, line, version),
    }
}

/// ADR 0018 §1, ADR 0038 §2, ADR 0039 §3: whether a listed profile shows
/// `custom`: a kind this release does not know, or a version outside its
/// verified set (for TensorRT-LLM, beside the torch build the profile's
/// `companions` record; for TensorFold's native line, its certified set).
pub fn listed_custom(engine: Option<Engine>, version: &str, profile: &Value) -> bool {
    engine.is_none_or(|engine| {
        !is_verified_profile(
            engine,
            profile_line(profile),
            version,
            profile["companions"][crate::tensorrt_llm::TORCH].as_str(),
        )
    })
}

/// ADR 0038 §2: what a version check read: the profile's `build_fingerprint`
/// and, for TensorRT-LLM, the versions of its companion distributions
/// ([`crate::tensorrt_llm::COMPANIONS`]) the same query read, recorded as the
/// profile's `companions`. Every other engine has none.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CheckedVersion {
    pub build_fingerprint: String,
    pub companions: BTreeMap<String, String>,
}

impl From<String> for CheckedVersion {
    fn from(build_fingerprint: String) -> Self {
        Self {
            build_fingerprint,
            companions: BTreeMap::new(),
        }
    }
}

impl From<&str> for CheckedVersion {
    fn from(build_fingerprint: &str) -> Self {
        build_fingerprint.to_owned().into()
    }
}

/// ADR 0038 §2: a companion version as a version check may report it and a
/// profile may record it: 1-128 printable ASCII characters.
pub fn valid_companion_version(version: &str) -> bool {
    !version.is_empty() && version.len() <= 128 && version.bytes().all(|b| b.is_ascii_graphic())
}

/// ADR 0038 §2: a profile's `companions`, stated only when non-empty so
/// every other profile is unchanged.
pub fn put_companions(profile: &mut Value, companions: &BTreeMap<String, String>) {
    if !companions.is_empty() {
        profile["companions"] = serde_json::json!(companions);
    }
}

/// ADR 0038 §2: `companions` belong to a TensorRT-LLM profile only, name
/// distributions of [`crate::tensorrt_llm::COMPANIONS`], and hold versions.
pub fn check_companions(
    engine: Engine,
    companions: &BTreeMap<String, String>,
) -> Result<(), String> {
    if companions.is_empty() {
        return Ok(());
    }
    if engine != Engine::TensorrtLlm {
        return Err(format!(
            "companions are recorded for TensorRT-LLM only, not {}",
            engine.name()
        ));
    }
    for (name, version) in companions {
        if !crate::tensorrt_llm::COMPANIONS.contains(&name.as_str()) {
            return Err(format!(
                "{name:?} is not one of the companions {}",
                crate::tensorrt_llm::COMPANIONS.join(", ")
            ));
        }
        if !valid_companion_version(version) {
            return Err(format!(
                "{name}'s version must be 1-128 printable characters"
            ));
        }
    }
    Ok(())
}

/// ADR 0018 §1: the version an engines listing shows and derives `custom`
/// from: the one the host reports, else the profile's `build_fingerprint`.
/// ADR 0029 §2: a llama.cpp host reports the version a `libllama.so.X.Y.Z`
/// name gives, which cannot tell a `-dev` build or its commit, so its
/// listing shows the fingerprint `engine add` read (`<v>+<commit>`).
pub fn listed_version(
    engine: Option<Engine>,
    reported: Option<&str>,
    build_fingerprint: Option<&str>,
) -> String {
    // ADR 0031 §1: a custom engine's version is its manifest's, never what a
    // host's measurement of a shared installation reports.
    let reported = reported
        .filter(|v| !v.is_empty() && !matches!(engine, Some(Engine::Llamacpp | Engine::Custom)));
    reported
        .or(build_fingerprint)
        .unwrap_or("unknown")
        .to_owned()
}

/// ADR 0018 §5: the profile names standalone gives its environment-variable
/// installations (`CAPYCTL_VLLM_BIN`, `CAPYCTL_SGLANG_BIN`,
/// `CAPYCTL_TENSORFOLD_BIN`, ADR 0029 §2, `CAPYCTL_LLAMACPP_BIN` and, ADR
/// 0038 §2, `CAPYCTL_TENSORRT_LLM_BIN`).
pub const ENVIRONMENT_PROFILES: &[&str] = &[
    "local",
    "local-vllm",
    "local-sglang",
    "local-tensorfold",
    "local-llamacpp",
    "local-tensorrt-llm",
];

/// Bounds on operator-authored identifiers and inventory collections, shared
/// by host-document parsing and the authenticated server-side reader.
pub const MAX_PUBLISHED_ITEMS: usize = 128;
pub fn valid_published_name(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 256
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.:/".contains(&b))
}

/// Cgroup diagnostic tokens are bounded independently of identifiers. An unsafe
/// environment-derived path is replaced by the producer, never sent verbatim.
pub const MAX_MEMORY_SOURCE: usize = 512;
pub fn valid_memory_source(value: &str) -> bool {
    let bytes = value.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= MAX_MEMORY_SOURCE
        && bytes.iter().enumerate().all(|(i, &b)| match b {
            b'\\' => {
                bytes.get(i + 1) == Some(&b'x')
                    && bytes
                        .get(i + 2..i + 4)
                        .is_some_and(|hex| hex.iter().all(u8::is_ascii_hexdigit))
            }
            _ => b.is_ascii_alphanumeric() || b"-_.:/@".contains(&b),
        })
}

/// ADR 0018 §1: short lowercase identifiers, safe in a JSON path and a
/// status table.
pub fn valid_profile_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= 64
        && (bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit())
        && bytes
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-' || *b == b'_')
}

/// ADR 0044 §§4–5: provenance accompanies, never replaces, measured identity.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InstallReceipt {
    pub operation_id: String,
    pub directory: PathBuf,
    pub spec_digest: String,
    pub plan_digest: String,
    pub receipt_sha256: String,
}

impl InstallReceipt {
    pub fn valid(&self) -> bool {
        !self.operation_id.is_empty()
            && self.operation_id.len() <= 128
            && self
                .operation_id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b))
            && self.directory.is_absolute()
            && self.directory.file_name().and_then(|s| s.to_str())
                == Some(self.operation_id.as_str())
            && self.directory.components().all(|c| {
                matches!(
                    c,
                    std::path::Component::RootDir | std::path::Component::Normal(_)
                )
            })
            && [&self.spec_digest, &self.plan_digest, &self.receipt_sha256]
                .iter()
                .all(|hash| {
                    hash.len() == 64
                        && hash
                            .bytes()
                            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
                })
    }
}

/// What `capyctl engine add` measured and the operator chose.
#[derive(Debug, Clone)]
pub struct ProfileSpec {
    pub engine: Engine,
    pub executable: PathBuf,
    pub build_fingerprint: String,
    pub deep_park: bool,
    pub installation_drift: InstallationDrift,
    pub args: Vec<String>,
    /// SPEC §13.3 amendment (owner decision 2026-09-25): the CUDA toolkit root
    /// `engine add` detected ([`detect_cuda_home`]); written as `cuda_home`.
    pub cuda_home: Option<PathBuf>,
    /// ADR 0014 §8: the security-sensitive options this installation approves
    /// (`--approve-option`), written as `security.approved_options`.
    pub approved_options: Vec<String>,
    /// ADR 0014 §8: the directories an approved path option may name
    /// (`--approve-path`), written as `security.approved_paths`.
    pub approved_paths: Vec<String>,
    /// ADR 0028 §2.1: the profile's own engine environment (`--env`), written
    /// as `env`. Checked like YAML by [`check_profile`].
    pub env: BTreeMap<String, String>,
    /// ADR 0028 §2.1: the names and globs deployments may set
    /// (`--approve-env`), written as `security.approved_env`.
    pub approved_env: Vec<String>,
    /// Spec §3, ADR 0014 §8: whether deployments may set
    /// `engine_config.trust_remote_code: true` and run the Python a checkpoint
    /// ships (`--allow-remote-code`), written as `security.trust_remote_code`.
    pub trust_remote_code: bool,
    /// ADR 0033 §1, contract decision 3: the LMCache package `engine add`
    /// found in the registered environment (version and ADR 0008 digest),
    /// written as `lmcache`; `None` when the environment holds none.
    pub lmcache: Option<crate::lmcache::LmcacheRegistration>,
    /// ADR 0039 §1: the TensorFold line, written as `line: native` for the
    /// native line only (absent means `python`, so every other profile is
    /// written exactly as before).
    pub line: TensorfoldLine,
    /// ADR 0039 §2, §7: what `engine add` recorded from a native release
    /// (the capabilities document's families, whether `SHA256SUMS` was
    /// checked), written as `native` on the native line only.
    pub native: Option<NativeRegistration>,
}

/// ADR 0014 §8: `security.approved_options` and `security.approved_paths`,
/// each stated only when non-empty so a default profile is unchanged. One
/// rule wherever a profile is written.
pub fn put_approvals(security: &mut Value, options: &[String], paths: &[String]) {
    if !options.is_empty() {
        security["approved_options"] = serde_json::json!(options);
    }
    if !paths.is_empty() {
        security["approved_paths"] = serde_json::json!(paths);
    }
}

/// The CUDA toolkit `capyctl engine add` records (SPEC §13.3 amendment, owner
/// decision 2026-09-25): `CUDA_HOME` when it names an absolute, normalized
/// directory holding `bin/nvcc`, else `/usr/local/cuda` when it holds
/// `bin/nvcc`, else none (the engine PATH then stays minimal). The operator
/// adding the engine is the host administrator approving it, as for the
/// executable.
pub fn detect_cuda_home(
    cuda_home_env: Option<&str>,
    has_nvcc: impl Fn(&Path) -> bool,
) -> Option<PathBuf> {
    detect_cuda_home_in(cuda_home_env, Path::new(DEFAULT_CUDA_HOME), has_nvcc)
}

/// The toolkit CUDA's own installer links when `CUDA_HOME` names none.
pub const DEFAULT_CUDA_HOME: &str = "/usr/local/cuda";

/// As [`detect_cuda_home`], with `default` in place of [`DEFAULT_CUDA_HOME`].
pub fn detect_cuda_home_in(
    cuda_home_env: Option<&str>,
    default: &Path,
    has_nvcc: impl Fn(&Path) -> bool,
) -> Option<PathBuf> {
    let normalized = |path: &Path| {
        path.is_absolute()
            && path.components().all(|c| {
                matches!(
                    c,
                    std::path::Component::RootDir | std::path::Component::Normal(_)
                )
            })
    };
    cuda_home_env
        .map(|value| PathBuf::from(value.trim_end_matches('/')))
        .filter(|path| normalized(path) && has_nvcc(&path.join("bin/nvcc")))
        .or_else(|| has_nvcc(&default.join("bin/nvcc")).then(|| default.to_path_buf()))
}

/// ADR 0018 §1: the profile `engine add` writes. SPEC §13.3, ADR 0012: every
/// launch seals an inference key and a separate admin key, so both
/// references are named (the coordinator resolves them per launch). ADR 0008:
/// drift is stated only when refused, so a default profile is unchanged.
pub fn profile_document(spec: &ProfileSpec) -> Value {
    let mut security = serde_json::json!({
        "deep_park": if spec.deep_park { "enabled" } else { "disabled" },
        "trust_remote_code": spec.trust_remote_code,
        "credential_ref": "secret://engine-key",
        "admin_credential_ref": "secret://admin-key",
    });
    if spec.installation_drift == InstallationDrift::Refuse {
        security["installation_drift"] = "refuse".into();
    }
    put_approvals(&mut security, &spec.approved_options, &spec.approved_paths);
    // ADR 0028 §2.1: stated only when non-empty, so a default profile is unchanged.
    if !spec.approved_env.is_empty() {
        security["approved_env"] = serde_json::json!(spec.approved_env);
    }
    let mut profile = serde_json::json!({
        "engine": spec.engine.name(),
        "revision": 1,
        "executable": spec.executable.to_string_lossy(),
        "build_fingerprint": spec.build_fingerprint,
        "args": spec.args,
        "env": spec.env,
        "log_policy": {"max_file_bytes": "16MiB", "retained_files": 3},
        "security": security,
    });
    if let Some(cuda_home) = &spec.cuda_home {
        profile["cuda_home"] = cuda_home.to_string_lossy().into();
    }
    // ADR 0033 §1: stated only when registered, so a profile without LMCache
    // is unchanged.
    if let Some(lmcache) = &spec.lmcache {
        profile["lmcache"] = serde_json::json!(lmcache);
    }
    // ADR 0039 §1: stated only for the native line, so a Python-line
    // profile is written byte for byte as before.
    if spec.engine == Engine::Tensorfold && spec.line.is_native() {
        profile["line"] = TensorfoldLine::Native.name().into();
        if let Some(native) = &spec.native {
            profile["native"] = serde_json::json!(native);
        }
    }
    profile
}

/// ADR 0031 §1: what `capyctl engine add --custom` writes into a profile.
#[derive(Debug, Clone)]
pub struct CustomProfileSpec {
    pub executable: PathBuf,
    pub custom: crate::custom::CustomProfile,
    pub installation_drift: InstallationDrift,
    /// ADR 0028 §2.1: the profile's own engine environment (`--env`).
    pub env: BTreeMap<String, String>,
    /// ADR 0028 §2.1: the names deployments may set (`--approve-env`).
    pub approved_env: Vec<String>,
}

/// ADR 0031 §1, §4, §7: a custom engine's profile. It never parks
/// (`deep_park: disabled`), has no host-fixed arguments (the manifest is the
/// whole command) and no admin key. It names the engine-key reference as
/// every profile does (a start seals a per-launch key for every launch, as
/// for llama.cpp); the key reaches the engine, and travels on its requests,
/// only when the manifest renders `{api_key}`.
pub fn custom_profile_document(spec: &CustomProfileSpec) -> Value {
    let mut security = serde_json::json!({
        "deep_park": "disabled",
        "trust_remote_code": false,
        "credential_ref": "secret://engine-key",
    });
    if spec.installation_drift == InstallationDrift::Refuse {
        security["installation_drift"] = "refuse".into();
    }
    if !spec.approved_env.is_empty() {
        security["approved_env"] = serde_json::json!(spec.approved_env);
    }
    serde_json::json!({
        "engine": Engine::Custom.name(),
        "revision": 1,
        "executable": spec.executable.to_string_lossy(),
        "build_fingerprint": spec.custom.manifest.build_fingerprint(),
        "args": [],
        "env": spec.env,
        "log_policy": {"max_file_bytes": "16MiB", "retained_files": 3},
        "security": security,
        "custom": spec.custom,
    })
}

/// ADR 0018 §1, SPEC §15.3: a profile is written only if its name is valid
/// and it passes the rules deployment resolution applies.
pub fn check_profile(name: &str, profile: &Value) -> Result<(), ConfigError> {
    if !valid_profile_name(name) {
        return Err(ConfigError::new(
            ConfigErrorCode::UnsupportedCombination,
            "runtime_profiles",
            format!("profile name {name:?} must be 1-64 lowercase letters, digits, '-' or '_', starting with a letter or digit"),
        ));
    }
    crate::effective::check_runtime_profile(profile)
}

fn without_profiles(document: &Value) -> Value {
    let mut copy = document.clone();
    if let Some(map) = copy.as_object_mut() {
        map.remove("runtime_profiles");
        if let Some(host) = map.get_mut("host").and_then(Value::as_object_mut) {
            host.remove("runtime_profiles");
        }
    }
    copy
}

fn profile_names(document: &Value) -> std::collections::BTreeSet<String> {
    document["runtime_profiles"]
        .as_object()
        .or_else(|| document["host"]["runtime_profiles"].as_object())
        .map(|m| m.keys().cloned().collect())
        .unwrap_or_default()
}

/// ADR 0018 §3: whether `new` differs from `old` in runtime profiles alone.
pub fn only_profiles_differ(old: &Value, new: &Value) -> bool {
    without_profiles(old) == without_profiles(new)
}

/// Profiles in `old` that `new` no longer has.
pub fn removed_profiles(old: &Value, new: &Value) -> Vec<String> {
    profile_names(old)
        .difference(&profile_names(new))
        .cloned()
        .collect()
}

/// Profiles in `new` that `old` did not have.
pub fn added_profiles(old: &Value, new: &Value) -> Vec<String> {
    profile_names(new)
        .difference(&profile_names(old))
        .cloned()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_registration_refuses_unpublishable_fingerprint_before_writing() {
        let dir = tempfile::tempdir().unwrap();
        let path = engines_path(dir.path());
        let host: Value =
            serde_json::from_str(&crate::remote_roles::HostConfig::template(dir.path())).unwrap();
        let fixture: Value =
            serde_json::from_str(include_str!("../tests/fixtures/f2-deployment.json")).unwrap();
        let mut file = EnginesFile::load(&path).unwrap();
        file.profiles.insert(
            "local".into(),
            fixture["host"]["runtime_profiles"]["local"].clone(),
        );
        let lock = lock_engines(&path).unwrap();
        assert_eq!(write_engines(&file, &lock, Some(&host)).unwrap(), 1);
        let original = fs::read(&path).unwrap();

        for fingerprint in ["bad\nversion", "bad\u{200b}version", &"x".repeat(257)] {
            file.profiles.get_mut("local").unwrap()["build_fingerprint"] = fingerprint.into();
            let error = write_engines(&file, &lock, Some(&host)).unwrap_err();
            assert_eq!(
                error.path, "runtime_profiles.local.build_fingerprint",
                "{error}"
            );
            assert!(!error.detail.is_empty());
            assert_eq!(fs::read(&path).unwrap(), original);
            assert_eq!(EnginesFile::load(&path).unwrap().revision, 1);
            assert!(!custom_engines_beside(&path).exists());
        }
    }
}
