//! ADR 0044 §4 / SPEC §4.2: build owners have independent, capped budgets.
use super::{Error, Result};
use capyctl_config::engine_install::Limits;
use std::path::{Path, PathBuf};

pub struct Scope {
    pub path: PathBuf,
}
impl Scope {
    pub fn create(parent: &Path, id: &str, limits: &Limits) -> Result<Self> {
        let path = parent.join(format!("capyctl-install-{id}"));
        std::fs::create_dir(&path)?;
        let scope = Self { path };
        // ADR 0044 §4: delegation is usable only if escaped descendants can
        // also be killed. Opening without create never fabricates kernel support.
        std::fs::OpenOptions::new()
            .write(true)
            .open(scope.path.join("cgroup.kill"))
            .map_err(|_| Error::refuse("cgroup_kill_unavailable"))?;
        for (file, value) in [
            ("memory.max", limits.memory.to_string()),
            ("memory.swap.max", limits.swap.to_string()),
            (
                "cpu.max",
                format!("{} 100000", u64::from(limits.cpus) * 100000),
            ),
            ("pids.max", limits.processes.to_string()),
        ] {
            std::fs::write(scope.path.join(file), value)?;
        }
        Ok(scope)
    }
}
impl Drop for Scope {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir(&self.path);
    }
}
/// Read-only delegation prerequisites for inert previews. Execution verifies
/// actual child creation and every limit through `delegated_parent` again.
pub fn delegation_available() -> bool {
    use std::os::unix::ffi::OsStrExt;
    let Some(path) = current_parent() else {
        return false;
    };
    let Ok(name) = std::ffi::CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    if unsafe { libc::access(name.as_ptr(), libc::W_OK | libc::X_OK) } != 0 {
        return false;
    }
    let Ok(controllers) = std::fs::read_to_string(path.join("cgroup.subtree_control")) else {
        return false;
    };
    ["memory", "cpu", "pids"]
        .iter()
        .all(|needed| controllers.split_whitespace().any(|c| c == *needed))
        && path.join("cgroup.kill").exists()
        && path.join("memory.swap.max").exists()
}
pub fn delegated_parent() -> Option<PathBuf> {
    let path = current_parent()?;
    let probe = format!("probe-{}", ulid::Ulid::new());
    let limits = Limits {
        memory: 64 << 20,
        swap: 0,
        cpus: 1,
        timeout: 1,
        disk: 1,
        processes: 16,
    };
    Scope::create(&path, &probe, &limits).ok().map(|_| path)
}
pub fn headroom(reserve: u64, charges: u64, requested: u64) -> Result<()> {
    let text = std::fs::read_to_string("/proc/meminfo")?;
    let mut available = text
        .lines()
        .find_map(|line| {
            line.strip_prefix("MemAvailable:")
                .and_then(|s| s.split_whitespace().next())
                .and_then(|s| s.parse::<u64>().ok())
        })
        .ok_or_else(|| Error::refuse("memory_headroom_unknown"))?
        .saturating_mul(1024);
    if let Some(parent) = current_parent() {
        available = hierarchy_headroom(Path::new("/sys/fs/cgroup"), &parent, available)?;
    }
    if available.saturating_sub(reserve).saturating_sub(charges) < requested {
        return Err(Error::refuse("insufficient_memory_headroom"));
    }
    Ok(())
}

fn current_parent() -> Option<PathBuf> {
    let content = std::fs::read_to_string("/proc/self/cgroup").ok()?;
    let relative = content.lines().find_map(|line| line.strip_prefix("0::"))?;
    let path = Path::new("/sys/fs/cgroup").join(relative.trim_start_matches('/'));
    path.components()
        .all(|c| {
            matches!(
                c,
                std::path::Component::RootDir | std::path::Component::Normal(_)
            )
        })
        .then_some(path)
}

// ADR 0044 §4: global free RAM is not admission headroom when an ancestor
// cgroup can OOM first. Keep the worker's ceiling below observed parent space.
fn hierarchy_headroom(root: &Path, current: &Path, mut available: u64) -> Result<u64> {
    let mut path = current;
    for _ in 0..64 {
        if !path.starts_with(root) {
            return Err(Error::refuse("memory_headroom_unknown"));
        }
        match std::fs::read_to_string(path.join("memory.max")) {
            Ok(limit) if limit.trim() != "max" => {
                let limit: u64 = limit
                    .trim()
                    .parse()
                    .map_err(|_| Error::refuse("memory_headroom_unknown"))?;
                let used: u64 = std::fs::read_to_string(path.join("memory.current"))?
                    .trim()
                    .parse()
                    .map_err(|_| Error::refuse("memory_headroom_unknown"))?;
                available = available.min(limit.saturating_sub(used));
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        if path == root {
            return Ok(available);
        }
        path = path
            .parent()
            .ok_or_else(|| Error::refuse("memory_headroom_unknown"))?;
    }
    Err(Error::refuse("memory_headroom_unknown"))
}

pub fn disk_headroom(root: &Path, reserved: u64, requested: u64) -> Result<()> {
    use std::os::unix::ffi::OsStrExt;
    let path = std::ffi::CString::new(root.as_os_str().as_bytes())
        .map_err(|_| Error::refuse("install_root_unavailable"))?;
    let mut facts: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(path.as_ptr(), &mut facts) } != 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    let available = facts.f_bavail.saturating_mul(facts.f_frsize);
    if available.saturating_sub(reserved) < requested {
        return Err(Error::refuse("insufficient_disk_headroom"));
    }
    Ok(())
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ScopeIdentity {
    pub path: PathBuf,
    pub inode: u64,
    pub device: u64,
}
impl ScopeIdentity {
    pub fn read(path: &Path) -> Result<Self> {
        use std::os::unix::fs::MetadataExt;
        let metadata = std::fs::symlink_metadata(path)?;
        if !metadata.is_dir() {
            return Err(Error::refuse("cgroup_ownership_unknown"));
        }
        Ok(Self {
            path: path.into(),
            inode: metadata.ino(),
            device: metadata.dev(),
        })
    }
    pub fn populated(&self, operation: &str) -> Result<bool> {
        let expected = format!("capyctl-install-{operation}");
        if self.path.components().any(|c| {
            !matches!(
                c,
                std::path::Component::RootDir | std::path::Component::Normal(_)
            )
        }) {
            return Err(Error::refuse("cgroup_ownership_unknown"));
        }
        if !self.path.starts_with("/sys/fs/cgroup")
            || self.path.file_name().is_none_or(|n| n != expected.as_str())
        {
            return Err(Error::refuse("cgroup_ownership_unknown"));
        }
        let current = Self::read(&self.path)?;
        if current.inode != self.inode || current.device != self.device {
            return Err(Error::refuse("cgroup_ownership_unknown"));
        }
        let events = std::fs::read_to_string(self.path.join("cgroup.events"))?;
        match events
            .lines()
            .find_map(|line| line.strip_prefix("populated "))
        {
            Some("0") => Ok(false),
            Some("1") => Ok(true),
            _ => Err(Error::refuse("cgroup_ownership_unknown")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test] // T55: run explicitly on an account with delegated cgroup-v2 controls.
    #[ignore = "requires writable delegated cgroup-v2 memory, swap, CPU, process controls and cgroup.kill"]
    fn delegated_scope_has_enforced_limits_when_available() {
        let parent = delegated_parent().expect("required cgroup-v2 delegation unavailable");
        let limits = Limits {
            memory: 64 << 20,
            swap: 0,
            cpus: 1,
            timeout: 1,
            disk: 1,
            processes: 16,
        };
        let scope = Scope::create(&parent, &ulid::Ulid::new().to_string(), &limits).unwrap();
        assert_eq!(
            std::fs::read_to_string(scope.path.join("memory.max"))
                .unwrap()
                .trim(),
            limits.memory.to_string()
        );
        assert_eq!(
            std::fs::read_to_string(scope.path.join("pids.max"))
                .unwrap()
                .trim(),
            "16"
        );
    }

    #[test] // T55: ordinary directories cannot impersonate cgroup.kill support.
    fn scope_without_kill_support_is_refused() {
        let parent = tempfile::tempdir().unwrap();
        let limits = Limits {
            memory: 64 << 20,
            swap: 0,
            cpus: 1,
            timeout: 1,
            disk: 1,
            processes: 16,
        };
        let error = Scope::create(parent.path(), "missing-kill", &limits)
            .err()
            .expect("missing cgroup.kill was accepted");
        assert!(error.to_string().contains("cgroup_kill_unavailable"));
        assert!(!parent.path().join("capyctl-install-missing-kill").exists());
    }
}

#[cfg(test)]
#[test] // T55: synthetic controller facts test admission, not real enforcement.
fn parent_cgroup_headroom_is_not_mistaken_for_global_free_memory() {
    let home = tempfile::tempdir().unwrap();
    let child = home.path().join("worker-parent");
    std::fs::create_dir(&child).unwrap();
    std::fs::write(home.path().join("memory.max"), "800").unwrap();
    std::fs::write(home.path().join("memory.current"), "300").unwrap();
    std::fs::write(child.join("memory.max"), "1024").unwrap();
    std::fs::write(child.join("memory.current"), "100").unwrap();
    assert_eq!(hierarchy_headroom(home.path(), &child, 2000).unwrap(), 500);
    std::fs::write(home.path().join("memory.max"), "max").unwrap();
    assert_eq!(hierarchy_headroom(home.path(), &child, 2000).unwrap(), 924);
}
