//! ADR 0044 §4 / SPEC §4.2: build owners have independent, capped budgets.
use super::{Error, Result};
use keystone_config::engine_install::Limits;
use std::{
    ffi::{CStr, CString},
    fs::{File, OpenOptions},
    io::{Read, Write},
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::{
            ffi::OsStrExt,
            fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
        },
    },
    path::{Path, PathBuf},
};

pub struct Scope {
    pub path: PathBuf,
}
impl Scope {
    pub fn create(parent: &Path, id: &str, limits: &Limits) -> Result<Self> {
        let path = parent.join(format!("keystone-install-{id}"));
        std::fs::DirBuilder::new().mode(0o700).create(&path)?;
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
    delegated_candidates()
        .into_iter()
        .any(|path| candidate_delegatable(&path))
}
pub fn delegated_parent() -> Option<PathBuf> {
    let limits = Limits {
        memory: 64 << 20,
        swap: 0,
        cpus: 1,
        timeout: 1,
        disk: 1,
        processes: 16,
    };
    for path in delegated_candidates() {
        if !candidate_delegatable(&path) {
            continue;
        }
        let probe = format!("probe-{}", ulid::Ulid::new());
        if Scope::create(&path, &probe, &limits).is_ok() {
            return Some(path);
        }
    }
    None
}
fn candidate_delegatable(path: &Path) -> bool {
    let Ok(name) = CString::new(path.as_os_str().as_bytes()) else {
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
fn delegated_candidates() -> Vec<PathBuf> {
    let Some(self_cgroup) = current_parent() else {
        return Vec::new();
    };
    delegated_candidates_for(&self_cgroup, Path::new("/sys/fs/cgroup"))
}
fn is_systemd_unit_name(name: &std::ffi::OsStr) -> bool {
    let text = name.to_string_lossy();
    text.ends_with(".service") || text.ends_with(".scope") || text.ends_with(".slice")
}
fn delegated_candidates_for(self_cgroup: &Path, root: &Path) -> Vec<PathBuf> {
    let mut out = vec![self_cgroup.to_path_buf()];
    // Under Linux cgroup v2's no-internal-process rule, a running process in a
    // delegated unit lives inside a leaf subgroup (such as systemd's
    // `Delegate=yes` + `DelegateSubgroup=...`) whose own `cgroup.subtree_control`
    // is empty; worker scopes are siblings beneath the immediate parent
    // delegated directory. Never step out of a `.service`/`.scope` into a `.slice`.
    let self_is_subgroup = self_cgroup
        .file_name()
        .is_some_and(|name| !is_systemd_unit_name(name));
    if self_is_subgroup {
        if let Some(parent) = self_cgroup.parent() {
            let parent_is_slice = parent
                .file_name()
                .is_some_and(|name| name.to_string_lossy().ends_with(".slice"));
            if parent != root && parent.starts_with(root) && !parent_is_slice {
                out.push(parent.to_path_buf());
            }
        }
    }
    out
}
pub fn headroom(reserve: u64, charges: u64, requested: u64, observed: Option<u64>) -> Result<()> {
    let available = match observed {
        Some(available) => available,
        None => memory_headroom()?,
    };
    let available = available.saturating_sub(reserve).saturating_sub(charges);
    if available < requested {
        return Err(Error::refuse(format!(
            "insufficient_memory_headroom: requested {requested} bytes, available {available} bytes"
        )));
    }
    Ok(())
}

fn memory_headroom() -> Result<u64> {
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
    Ok(available)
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

pub fn disk_headroom(
    root: &Path,
    reserved: u64,
    requested: u64,
    observed: Option<u64>,
) -> Result<()> {
    let available = match observed {
        Some(available) => available,
        None => disk_available(root)?,
    };
    let available = available.saturating_sub(reserved);
    if available < requested {
        return Err(Error::refuse(format!(
            "insufficient_disk_headroom: requested {requested} bytes, available {available} bytes"
        )));
    }
    Ok(())
}

fn disk_available(root: &Path) -> Result<u64> {
    use std::os::unix::ffi::OsStrExt;
    let path = std::ffi::CString::new(root.as_os_str().as_bytes())
        .map_err(|_| Error::refuse("install_root_unavailable"))?;
    let mut facts: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(path.as_ptr(), &mut facts) } != 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(facts.f_bavail.saturating_mul(facts.f_frsize))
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
        self.owned(operation)?.populated()
    }

    pub(super) fn owned(&self, operation: &str) -> Result<OwnedScope> {
        self.owned_under(operation, Path::new("/sys/fs/cgroup"))
    }

    fn owned_under(&self, operation: &str, root: &Path) -> Result<OwnedScope> {
        let expected = format!("keystone-install-{operation}");
        if self.path.components().any(|component| {
            !matches!(
                component,
                std::path::Component::RootDir | std::path::Component::Normal(_)
            )
        }) || !self.path.starts_with(root)
            || self
                .path
                .file_name()
                .is_none_or(|name| name != expected.as_str())
        {
            return Err(Error::refuse("cgroup_ownership_unknown"));
        }
        // SPEC §4.2 / ADR 0044 §4: retain the verified directory descriptor
        // through events/kill, never re-open a possibly replaced path to signal.
        let mut directory = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(root)?;
        let mut components = self
            .path
            .strip_prefix(root)
            .map_err(|_| Error::refuse("cgroup_ownership_unknown"))?
            .components()
            .peekable();
        let mut parent = None;
        while let Some(component) = components.next() {
            let name = CString::new(component.as_os_str().as_bytes())
                .map_err(|_| Error::refuse("cgroup_ownership_unknown"))?;
            let next = scope_file(&directory, &name, libc::O_RDONLY | libc::O_DIRECTORY)?;
            if components.peek().is_none() {
                parent = Some((directory, name));
            }
            directory = next;
        }
        let metadata = directory.metadata()?;
        if metadata.ino() != self.inode || metadata.dev() != self.device {
            return Err(Error::refuse("cgroup_ownership_unknown"));
        }
        let (parent, name) = parent.ok_or_else(|| Error::refuse("cgroup_ownership_unknown"))?;
        Ok(OwnedScope {
            directory,
            parent,
            name,
        })
    }
}

pub(super) struct OwnedScope {
    directory: File,
    parent: File,
    name: CString,
}
impl OwnedScope {
    pub fn populated(&self) -> Result<bool> {
        let mut events = String::new();
        scope_file(&self.directory, c"cgroup.events", libc::O_RDONLY)?
            .take(4097)
            .read_to_string(&mut events)?;
        if events.len() > 4096 {
            return Err(Error::refuse("cgroup_ownership_unknown"));
        }
        match events
            .lines()
            .find_map(|line| line.strip_prefix("populated "))
        {
            Some("0") => Ok(false),
            Some("1") => Ok(true),
            _ => Err(Error::refuse("cgroup_ownership_unknown")),
        }
    }

    pub fn kill(&self) -> Result<()> {
        scope_file(&self.directory, c"cgroup.kill", libc::O_WRONLY)?.write_all(b"1")?;
        Ok(())
    }

    // SPEC §4.2 / ADR 0044 §4: remove only an empty, still-identical scope
    // through its held parent. Never remove a replacement at the saved path.
    pub fn remove_empty(&self) -> Result<()> {
        if self.populated()? {
            return Err(Error::refuse("cgroup_ownership_unknown"));
        }
        let current = scope_file(&self.parent, &self.name, libc::O_RDONLY | libc::O_DIRECTORY)?;
        let expected = self.directory.metadata()?;
        let observed = current.metadata()?;
        if expected.ino() != observed.ino() || expected.dev() != observed.dev() {
            return Err(Error::refuse("cgroup_ownership_unknown"));
        }
        // Linux cgroupfs forbids unprivileged cgroup directory renames
        // (`EINVAL` for RENAME_NOREPLACE, `EPERM` without CAP_SYS_ADMIN).
        // On real cgroup2, `unlinkat(..., AT_REMOVEDIR)` through the held
        // delegated parent atomically refuses populated scopes (`EBUSY`).
        if is_cgroup2(&self.parent) {
            if self.populated()? {
                return Err(Error::refuse("cgroup_ownership_unknown"));
            }
            // SAFETY: held parent descriptor and NUL-terminated name remain live.
            if unsafe {
                libc::unlinkat(
                    self.parent.as_raw_fd(),
                    self.name.as_ptr(),
                    libc::AT_REMOVEDIR,
                )
            } != 0
            {
                return Err(std::io::Error::last_os_error().into());
            }
            return Ok(());
        }
        // Move to a unique name, then recheck the moved inode: replacing the
        // original name between comparison and rename must never cause us to
        // remove an unverified scope. An unsuccessful attempt restores it.
        let retired = CString::new(format!(".keystone-install-retired-{}", ulid::Ulid::new()))
            .expect("generated cgroup name has no NUL");
        // SAFETY: names and the held parent descriptor remain live.
        // NOREPLACE never overwrites another scope.
        if unsafe {
            libc::renameat2(
                self.parent.as_raw_fd(),
                self.name.as_ptr(),
                self.parent.as_raw_fd(),
                retired.as_ptr(),
                libc::RENAME_NOREPLACE,
            )
        } != 0
        {
            return Err(std::io::Error::last_os_error().into());
        }
        let result = (|| {
            let moved = scope_file(&self.parent, &retired, libc::O_RDONLY | libc::O_DIRECTORY)?
                .metadata()?;
            if expected.ino() != moved.ino() || expected.dev() != moved.dev() || self.populated()? {
                return Err(Error::refuse("cgroup_ownership_unknown"));
            }
            // SAFETY: remove only the verified scope at its unique name.
            // The kernel also refuses removal if the cgroup became populated.
            if unsafe {
                libc::unlinkat(
                    self.parent.as_raw_fd(),
                    retired.as_ptr(),
                    libc::AT_REMOVEDIR,
                )
            } != 0
            {
                return Err(std::io::Error::last_os_error().into());
            }
            Ok(())
        })();
        if result.is_err() {
            // SAFETY: restore without overwriting any new original-name scope.
            let _ = unsafe {
                libc::renameat2(
                    self.parent.as_raw_fd(),
                    retired.as_ptr(),
                    self.parent.as_raw_fd(),
                    self.name.as_ptr(),
                    libc::RENAME_NOREPLACE,
                )
            };
        }
        result
    }
}

fn is_cgroup2(dir: &File) -> bool {
    // SAFETY: `statfs` is plain C data; `fstatfs` reads only from the live fd.
    let mut stat: libc::statfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstatfs(dir.as_raw_fd(), &mut stat) } != 0 {
        return false;
    }
    #[allow(clippy::unnecessary_cast)]
    let f_type = stat.f_type as u64;
    #[allow(clippy::unnecessary_cast)]
    let magic = libc::CGROUP2_SUPER_MAGIC as u64;
    f_type == magic
}

fn scope_file(parent: &File, name: &CStr, flags: libc::c_int) -> Result<File> {
    // SAFETY: the descriptor and terminated name remain live; no creation.
    let fd = unsafe {
        libc::openat(
            parent.as_raw_fd(),
            name.as_ptr(),
            flags | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    // SAFETY: openat returned one owned descriptor.
    Ok(unsafe { File::from_raw_fd(fd) })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test] // T57: identity evidence, not real cgroup enforcement.
    fn scope_identity_rejects_replacement_wrong_location_and_symlinked_ancestors() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("keystone-install-test");
        std::fs::create_dir(&path).unwrap();
        std::fs::write(path.join("cgroup.events"), "populated 1\n").unwrap();
        std::fs::write(path.join("cgroup.kill"), "").unwrap();
        let identity = ScopeIdentity::read(&path).unwrap();
        let owned = identity.owned_under("test", root.path()).unwrap();
        assert!(owned.populated().unwrap());
        owned.kill().unwrap();
        assert_eq!(
            std::fs::read_to_string(path.join("cgroup.kill")).unwrap(),
            "1"
        );
        assert!(identity.owned_under("other", root.path()).is_err());
        assert!(identity.owned("test").is_err());
        for forged in [
            ScopeIdentity {
                inode: identity.inode.wrapping_add(1),
                ..identity.clone()
            },
            ScopeIdentity {
                device: identity.device.wrapping_add(1),
                ..identity.clone()
            },
        ] {
            assert!(forged.owned_under("test", root.path()).is_err());
        }
        assert!(owned.remove_empty().is_err());
        std::fs::write(path.join("cgroup.events"), "populated 0\n").unwrap();
        assert!(
            owned.remove_empty().is_err(),
            "ordinary fixture files prevent rmdir"
        );
        assert!(path.is_dir(), "failed removal restores the verified name");
        assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 1);
        std::fs::rename(&path, root.path().join("old")).unwrap();
        std::fs::create_dir(&path).unwrap();
        assert!(identity.owned_under("test", root.path()).is_err());
        std::fs::write(root.path().join("old/cgroup.events"), "populated 0\n").unwrap();
        assert!(owned.remove_empty().is_err());
        assert!(path.is_dir());
        std::fs::remove_dir(&path).unwrap();
        std::os::unix::fs::symlink(root.path().join("old"), &path).unwrap();
        assert!(identity.owned_under("test", root.path()).is_err());
        let alias = root.path().join("alias");
        std::os::unix::fs::symlink(root.path(), &alias).unwrap();
        let mut aliased = identity.clone();
        aliased.path = alias.join("old/../keystone-install-test");
        assert!(aliased.owned_under("test", root.path()).is_err());
        std::fs::create_dir(root.path().join("nested")).unwrap();
        let nested = root.path().join("nested/keystone-install-test");
        std::fs::rename(root.path().join("old"), &nested).unwrap();
        let mut linked = ScopeIdentity::read(&nested).unwrap();
        linked.path = alias.join("nested/keystone-install-test");
        assert!(linked.owned_under("test", root.path()).is_err());
        std::fs::write(nested.join("cgroup.events"), "populated unknown\n").unwrap();
        assert!(ScopeIdentity::read(&nested)
            .unwrap()
            .owned_under("test", root.path())
            .unwrap()
            .populated()
            .is_err());
    }
    #[test] // T57: run explicitly on an account with delegated cgroup-v2 controls.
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
        let operation = ulid::Ulid::new().to_string();
        let scope = Scope::create(&parent, &operation, &limits).unwrap();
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
        ScopeIdentity::read(&scope.path)
            .unwrap()
            .owned(&operation)
            .unwrap()
            .remove_empty()
            .unwrap();
        assert!(!scope.path.exists());
    }

    #[test] // T57: subgroup sibling lookup never escapes a systemd unit into a slice.
    fn delegated_candidates_include_parent_only_for_leaf_subgroups() {
        let root = Path::new("/sys/fs/cgroup");
        assert_eq!(
            delegated_candidates_for(
                Path::new("/sys/fs/cgroup/system.slice/keystone-standalone.service/agent"),
                root,
            ),
            vec![
                PathBuf::from("/sys/fs/cgroup/system.slice/keystone-standalone.service/agent"),
                PathBuf::from("/sys/fs/cgroup/system.slice/keystone-standalone.service"),
            ]
        );
        assert_eq!(
            delegated_candidates_for(
                Path::new("/sys/fs/cgroup/user.slice/user-1000.slice/user@1000.service/app.slice/foo.scope"),
                root,
            ),
            vec![PathBuf::from(
                "/sys/fs/cgroup/user.slice/user-1000.slice/user@1000.service/app.slice/foo.scope"
            )]
        );
        assert_eq!(
            delegated_candidates_for(Path::new("/sys/fs/cgroup/system.slice/agent"), root),
            vec![PathBuf::from("/sys/fs/cgroup/system.slice/agent")]
        );
    }

    #[test] // T57: ordinary directories cannot impersonate cgroup.kill support.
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
        assert!(!parent.path().join("keystone-install-missing-kill").exists());
    }
}

#[cfg(test)]
#[test] // T57: synthetic controller facts test admission, not real enforcement.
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
