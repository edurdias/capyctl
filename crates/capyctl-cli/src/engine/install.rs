//! SPEC §15.3, ADR 0044: local facts and data verification only; no installer.

use super::error;
use crate::output::StructuredError;
use capyctl_config::engine_install::{self, HostFacts, Limits, Platform, PythonAvailable};
use serde_json::Value;
use std::path::{Component, Path, PathBuf};

pub(super) fn execute(
    file: &Path,
    preview: bool,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<Value, StructuredError> {
    // ADR 0044: refuse before reading the spec, facts, role config or state.
    if !preview {
        return Err(error(
            "not_implemented",
            "engine installation is not implemented in this build; use --preview to inspect a plan",
        ));
    }
    let spec = engine_install::load(file).map_err(install_error)?;
    let host = host_facts(env)?;
    // ADR 0044 §3: a preview authorizes one immutable operation, never retries.
    let operation = ulid::Ulid::new().to_string();
    let plan =
        engine_install::preview_for_operation(&spec, &host, &operation).map_err(install_error)?;
    serde_json::to_value(plan).map_err(|e| error("internal", e.to_string()))
}

fn install_error(refusal: engine_install::InstallError) -> StructuredError {
    error("invalid_engine_install", refusal.to_string())
}

fn root_error(message: impl Into<String>) -> StructuredError {
    error("install_root_unavailable", message)
}

fn host_facts(env: &dyn Fn(&str) -> Option<String>) -> Result<HostFacts, StructuredError> {
    // SPEC §15.3, ADR 0044: use the executing user's home, never a system root.
    let home = env("HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .ok_or_else(|| root_error("HOME is required for user-local engine installation"))?;
    if !home.is_absolute() || home.parent().is_none() {
        return Err(root_error("HOME must be an absolute user home directory"));
    }
    let home = home
        .canonicalize()
        .map_err(|e| root_error(format!("cannot inspect HOME: {e}")))?;
    if !home.is_dir() || home.parent().is_none() {
        return Err(root_error("HOME must resolve to a user home directory"));
    }
    let data = env("XDG_DATA_HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".local/share"));
    let install_root = directory_destination(&data.join("capyctl/engine-installs"))?;
    if !install_root.starts_with(&home) {
        return Err(root_error(
            "XDG_DATA_HOME/capyctl/engine-installs must remain under HOME",
        ));
    }

    // ADR 0044: exact interpreter identity is an explicit operator fact. In
    // particular, PATH discovery and `python --version` are not preview actions.
    let version = env("CAPYCTL_INSTALL_PYTHON_VERSION").filter(|value| !value.is_empty());
    let executable = env("CAPYCTL_INSTALL_PYTHON_EXECUTABLE").filter(|value| !value.is_empty());
    let python = match (version, executable) {
        (Some(version), Some(executable)) => {
            let executable = PathBuf::from(executable);
            if !executable.is_absolute() {
                return Err(error(
                    "python_unavailable",
                    "CAPYCTL_INSTALL_PYTHON_EXECUTABLE must be an absolute interpreter path; preview never probes Python",
                ));
            }
            Some(PythonAvailable {
                version,
                executable,
            })
        }
        (None, None) => None,
        _ => {
            return Err(error(
                "python_unavailable",
                "supply both CAPYCTL_INSTALL_PYTHON_VERSION and CAPYCTL_INSTALL_PYTHON_EXECUTABLE as exact local facts; preview never probes Python",
            ));
        }
    };
    Ok(HostFacts {
        platform: Platform {
            os: std::env::consts::OS.into(),
            arch: std::env::consts::ARCH.into(),
        },
        python,
        // ADR 0044: conservative local caps, not an enforced memory guarantee.
        policy: Limits {
            memory: 12 * 1024 * 1024 * 1024,
            swap: 0,
            cpus: 2,
            timeout: 3600,
            disk: 30 * 1024 * 1024 * 1024,
            processes: 256,
        },
        // No delegated cgroup or strict sandbox has been established here.
        cgroup_available: false,
        strict_sandbox_available: false,
        install_root,
        home,
        tool_directories: Vec::new(),
        allowed_mirror_origins: Vec::new(),
    })
}

/// Resolve existing ancestors without creating a destination. Canonicalizing
/// the nearest existing directory also refuses an XDG symlink escaping HOME.
fn directory_destination(path: &Path) -> Result<PathBuf, StructuredError> {
    if !path.is_absolute() || path.components().any(|c| c == Component::ParentDir) {
        return Err(root_error("XDG_DATA_HOME must be absolute without '..'"));
    }
    let mut ancestor = path;
    let mut missing = Vec::new();
    loop {
        match std::fs::symlink_metadata(ancestor) {
            Ok(_) => {
                let mut resolved = ancestor
                    .canonicalize()
                    .map_err(|e| root_error(format!("cannot resolve installation root: {e}")))?;
                if !resolved.is_dir() {
                    return Err(root_error("installation root ancestor is not a directory"));
                }
                for name in missing.into_iter().rev() {
                    resolved.push(name);
                }
                return Ok(resolved);
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                missing.push(ancestor.file_name().ok_or_else(|| {
                    root_error("installation root has no existing directory ancestor")
                })?);
                ancestor = ancestor.parent().ok_or_else(|| {
                    root_error("installation root has no existing directory ancestor")
                })?;
            }
            Err(e) => return Err(root_error(format!("cannot inspect installation root: {e}"))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // T54: facts are explicit, conservative and do not create the destination.
    #[test]
    fn local_facts_are_read_only_and_have_conservative_caps() {
        let dir = tempfile::tempdir().unwrap();
        let facts = host_facts(&|key| match key {
            "HOME" => Some(dir.path().to_string_lossy().into_owned()),
            "CAPYCTL_INSTALL_PYTHON_VERSION" => Some("3.12.12".into()),
            "CAPYCTL_INSTALL_PYTHON_EXECUTABLE" => Some("/home/me/bin/python".into()),
            _ => None,
        })
        .unwrap();
        assert_eq!(facts.platform.os, std::env::consts::OS);
        assert_eq!(facts.platform.arch, std::env::consts::ARCH);
        assert_eq!(facts.policy.memory, 12 * 1024 * 1024 * 1024);
        assert_eq!(facts.policy.swap, 0);
        assert_eq!(facts.policy.cpus, 2);
        assert_eq!(facts.policy.timeout, 3600);
        assert_eq!(facts.policy.disk, 30 * 1024 * 1024 * 1024);
        assert_eq!(facts.policy.processes, 256);
        assert!(!facts.cgroup_available);
        assert!(!facts.strict_sandbox_available);
        assert_eq!(
            facts.install_root,
            dir.path()
                .canonicalize()
                .unwrap()
                .join(".local/share/capyctl/engine-installs")
        );
        let python = facts.python.unwrap();
        assert_eq!(python.version, "3.12.12");
        assert_eq!(python.executable, Path::new("/home/me/bin/python"));
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    // T54: an explicitly selected data root under HOME is honored, not created.
    #[test]
    fn local_xdg_destination_is_read_only() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        let facts = host_facts(&|key| match key {
            "HOME" => Some(dir.path().to_string_lossy().into_owned()),
            "XDG_DATA_HOME" => Some(data.to_string_lossy().into_owned()),
            _ => None,
        })
        .unwrap();
        assert_eq!(
            facts.install_root,
            dir.path()
                .canonicalize()
                .unwrap()
                .join("data/capyctl/engine-installs")
        );
        assert!(facts.python.is_none());
        assert!(!data.exists());
    }

    // T54: a service account without a suitable home cannot select another root.
    #[test]
    fn unavailable_home_and_relative_interpreter_are_refused() {
        assert_eq!(
            host_facts(&|_| None).err().unwrap().code,
            "install_root_unavailable"
        );
        let dir = tempfile::tempdir().unwrap();
        let err = host_facts(&|key| match key {
            "HOME" => Some(dir.path().to_string_lossy().into_owned()),
            "CAPYCTL_INSTALL_PYTHON_VERSION" => Some("3.12.12".into()),
            "CAPYCTL_INSTALL_PYTHON_EXECUTABLE" => Some("python".into()),
            _ => None,
        })
        .err()
        .unwrap();
        assert_eq!(err.code, "python_unavailable");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }
}
