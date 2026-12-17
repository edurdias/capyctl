use std::fs::File;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

fn reject(at: &Path, why: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        format!("unsafe controller lock path {}: {why}", at.display()),
    )
}

// O_PATH retains unreadable directories/files without needing access that
// 0.2.0 repaired. Linux procfs resolves this held descriptor, not the original
// mutable pathname. Allocate only when an actual permission repair is needed.
fn repair_mode(file: &File, mode: u32) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::PermissionsExt;

    std::fs::set_permissions(
        format!("/proc/self/fd/{}", file.as_raw_fd()),
        std::fs::Permissions::from_mode(mode),
    )
}

/// The exact directory decision performed under controller ownership.
pub fn directory_permission_repair(
    path: &Path,
    metadata: &std::fs::Metadata,
    uid: u32,
) -> io::Result<Option<u32>> {
    if !metadata.is_dir() || metadata.uid() != uid {
        return Err(reject(path, "not a directory owned by you"));
    }
    Ok((metadata.mode() & 0o7777 != 0o700).then_some(0o700))
}

/// The exact SQLite permission repair; unsafe leaves are left for validation.
pub fn database_permission_repair(metadata: &std::fs::Metadata, uid: u32) -> Option<u32> {
    (metadata.is_file()
        && metadata.nlink() == 1
        && metadata.uid() == uid
        && metadata.mode() & 0o7777 != 0o600)
        .then_some(0o600)
}

/// The exact parent-first directory scope of guarded startup permission repairs.
pub fn permission_repair_directories<'a>(
    directory: &'a Path,
    repairable_root: &Path,
) -> Vec<&'a Path> {
    let mut directories: Vec<_> = directory
        .ancestors()
        .take_while(|component| component.starts_with(repairable_root))
        .collect();
    directories.reverse();
    directories
}

fn missing_directory_permission(at: &Path, permission: &str, mode: &str) -> io::Error {
    // State path validation guarantees UTF-8. Single-quote the operand, escaping
    // embedded quotes, so copying this command never interprets path contents.
    let quoted = at.to_string_lossy().replace('\'', "'\\''");
    reject(
        at,
        &format!("owner {permission} permission is missing; run chmod {mode} -- '{quoted}'"),
    )
}

/// SPEC §13.3: the same non-writing path rule for startup and inspection.
/// Missing ancestors are skipped, but the nearest existing chain is checked.
pub fn validate_controller_lock_path(path: &Path) -> io::Result<()> {
    validate_controller_lock_path_with(path, None, &|path| std::fs::symlink_metadata(path))
}

/// The same rule, except that `repairable_root` and the directories below it
/// may be group- or other-writable: the owner repairs them only after winning
/// the lock ([`ControllerLock::repair_private_state`]). Every ancestor above
/// the root keeps the protected rule, and none may be a symbolic link.
pub fn validate_controller_lock_path_with_repairable_root(
    path: &Path,
    repairable_root: &Path,
) -> io::Result<()> {
    validate_controller_lock_path_with(path, Some(repairable_root), &|path| {
        std::fs::symlink_metadata(path)
    })
}

/// The startup path decision with a caller-selected non-writing resolver.
/// `repairable_root` is the same boundary passed to guarded startup repairs.
pub fn validate_controller_lock_path_with(
    path: &Path,
    repairable_root: Option<&Path>,
    metadata_at: &impl Fn(&Path) -> io::Result<std::fs::Metadata>,
) -> io::Result<()> {
    let text = path
        .to_str()
        .ok_or_else(|| reject(path, "the path is not valid UTF-8"))?;
    if !text.starts_with('/')
        || text.len() > 4096
        || text.chars().any(char::is_control)
        || text[1..]
            .split('/')
            .any(|part| matches!(part, "" | "." | ".."))
    {
        return Err(reject(path, "the path must be absolute and normalized"));
    }
    let parent = path
        .parent()
        .ok_or_else(|| reject(path, "the path has no parent directory"))?;
    if let Some(root) = repairable_root {
        if !parent.starts_with(root) {
            return Err(reject(
                path,
                "the lock directory is not inside the repairable state root",
            ));
        }
    }
    let service_uid = std::fs::metadata("/proc/self")?.uid();
    // Only a directory whose immediate required child is absent needs write
    // permission before the flock. Existing-lock owners may repair searchable,
    // unreadable and unwritable directories after they acquire it.
    let mut missing_child = match metadata_at(path) {
        Ok(_) => false,
        Err(error) if error.kind() == io::ErrorKind::NotFound => true,
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied => false,
        Err(error) => return Err(error),
    };
    for component in parent.ancestors() {
        let repairable = repairable_root.is_some_and(|root| component.starts_with(root));
        let metadata = match metadata_at(component) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                missing_child = true;
                continue;
            }
            // Continue upwards to name the unsearchable directory itself
            // instead of reporting EACCES on one of its descendants.
            Err(error)
                if repairable_root.is_some() && error.kind() == io::ErrorKind::PermissionDenied =>
            {
                continue;
            }
            Err(error) => return Err(error),
        };
        if metadata.file_type().is_symlink() {
            return Err(reject(
                parent,
                "the directory is reached through a symbolic link; name its real path",
            ));
        }
        if !metadata.is_dir() {
            return Err(reject(component, "not a directory"));
        }
        // A repairable directory is chmod'd later, which only its owner may do.
        let owners: &[u32] = if repairable {
            &[service_uid]
        } else {
            &[0, service_uid]
        };
        if !owners.contains(&metadata.uid()) {
            return Err(reject(
                component,
                "owned by another user; keystone keeps its state only under directories \
                 owned by you or root",
            ));
        }
        // SPEC §13.2: the only repair exception is when directory permissions
        // prevent reaching or creating the lock before ownership is held.
        if metadata.uid() == service_uid && metadata.mode() & 0o100 == 0 {
            return Err(missing_directory_permission(component, "search", "u+x"));
        }
        if repairable_root.is_some()
            && metadata.uid() == service_uid
            && missing_child
            && metadata.mode() & 0o200 == 0
        {
            return Err(missing_directory_permission(component, "write", "u+w"));
        }
        missing_child = false;
        if !repairable && metadata.mode() & 0o022 != 0 {
            return Err(reject(
                component,
                &format!(
                    "writable by group or other users (mode {:o}); keystone keeps its \
                 state only under directories only you or root can write: use a \
                 state directory elsewhere (the default is ~/.local/state/keystone), \
                 or remove group and other write from this directory",
                    metadata.mode() & 0o7777
                ),
            ));
        }
    }
    Ok(())
}

/// The existing lock-file metadata rule, without opening or locking it.
pub fn validate_controller_lock_metadata(
    path: &Path,
    metadata: &std::fs::Metadata,
    uid: u32,
) -> io::Result<()> {
    if !metadata.is_file()
        || metadata.nlink() != 1
        || ![0, uid].contains(&metadata.uid())
        || metadata.mode() & 0o022 != 0
    {
        return Err(reject(
            path,
            "not a single-link regular file owned by you that only you can write",
        ));
    }
    Ok(())
}

/// Exclusive controller-process ownership held for this guard's lifetime.
pub struct ControllerLock {
    _file: nix::fcntl::Flock<File>,
}

impl ControllerLock {
    pub fn acquire(path: &Path) -> io::Result<Self> {
        Self::acquire_checked(path, None)
    }

    /// [`Self::acquire`] for a state root the owner may still repair: the
    /// directories from `repairable_root` down to the lock's own may carry
    /// loose modes, and nothing is chmod'd before this lock is won. Use
    /// [`Self::repair_private_state`] afterwards, under the guard.
    pub fn acquire_with_repairable_root(path: &Path, repairable_root: &Path) -> io::Result<Self> {
        Self::acquire_checked(path, Some(repairable_root))
    }

    fn acquire_checked(path: &Path, repairable_root: Option<&Path>) -> io::Result<Self> {
        use std::os::unix::fs::{MetadataExt, OpenOptionsExt};

        validate_controller_lock_path_with(path, repairable_root, &|path| {
            std::fs::symlink_metadata(path)
        })?;
        let service_uid = std::fs::metadata("/proc/self")?.uid();

        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .mode(0o600)
            .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK | nix::libc::O_CLOEXEC)
            .open(path)?;
        let metadata = file.metadata()?;
        validate_controller_lock_metadata(path, &metadata, service_uid)?;
        let locked = nix::fcntl::Flock::lock(file, nix::fcntl::FlockArg::LockExclusiveNonblock)
            .map_err(|(_, error)| io::Error::from_raw_os_error(error as i32))?;
        let retained = std::fs::symlink_metadata(path)?;
        if retained.dev() != metadata.dev() || retained.ino() != metadata.ino() {
            return Err(reject(path, "the file was replaced while it was opened"));
        }
        Ok(Self { _file: locked })
    }

    /// Whether the file held by this guard is still the one at `path`.
    pub fn holds(&self, path: &Path) -> io::Result<()> {
        let held = self._file.metadata()?;
        let named = std::fs::symlink_metadata(path)?;
        if named.dev() != held.dev() || named.ino() != held.ino() {
            return Err(reject(path, "the lock file was replaced while it was held"));
        }
        Ok(())
    }

    /// SPEC §13.2 (0.2.0 startup repairs, now under this guard): tighten the
    /// owner's directories from `repairable_root` down to the lock's directory
    /// to 0700 and the named SQLite files, when they are single-link regular
    /// files the owner holds, to 0600. Directories are opened without following
    /// links and changed through the descriptor, so a swapped path is never
    /// chmod'd; the lock file is checked against its path before and after.
    /// A file this cannot or must not repair is left for the caller's own
    /// validation to refuse.
    pub fn repair_private_state(
        &self,
        lock_path: &Path,
        repairable_root: &Path,
        database_files: &[PathBuf],
    ) -> io::Result<()> {
        use std::os::unix::fs::OpenOptionsExt;

        let directory = lock_path
            .parent()
            .ok_or_else(|| reject(lock_path, "the path has no parent directory"))?;
        if !directory.starts_with(repairable_root) {
            return Err(reject(
                lock_path,
                "the lock directory is not inside the repairable state root",
            ));
        }
        let service_uid = std::fs::metadata("/proc/self")?.uid();
        self.holds(lock_path)?;
        let chain = permission_repair_directories(directory, repairable_root);
        for component in chain {
            let opened = std::fs::OpenOptions::new()
                .read(true)
                .custom_flags(
                    nix::libc::O_PATH
                        | nix::libc::O_DIRECTORY
                        | nix::libc::O_NOFOLLOW
                        | nix::libc::O_CLOEXEC,
                )
                .open(component)?;
            let before = opened.metadata()?;
            if let Some(mode) = directory_permission_repair(component, &before, service_uid)? {
                repair_mode(&opened, mode)?;
            }
            let named = std::fs::symlink_metadata(component)?;
            if named.dev() != before.dev() || named.ino() != before.ino() {
                return Err(reject(
                    component,
                    "the directory was replaced while repaired",
                ));
            }
        }
        self.holds(lock_path)?;
        for path in database_files {
            let Ok(opened) = std::fs::OpenOptions::new()
                .read(true)
                .custom_flags(nix::libc::O_PATH | nix::libc::O_NOFOLLOW | nix::libc::O_CLOEXEC)
                .open(path)
            else {
                continue;
            };
            let metadata = opened.metadata()?;
            if let Some(mode) = database_permission_repair(&metadata, service_uid) {
                repair_mode(&opened, mode)?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn startup_repairs_stop_at_the_owner_held_root() {
        let fixture = tempfile::tempdir().unwrap();
        std::fs::set_permissions(fixture.path(), std::fs::Permissions::from_mode(0o777)).unwrap();
        let writable = std::fs::symlink_metadata(fixture.path()).unwrap();
        std::fs::set_permissions(fixture.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
        let protected = std::fs::symlink_metadata(fixture.path()).unwrap();
        let root = Path::new("/home/me/state");
        let lock = Path::new("/home/me/state/server/controller.lock");
        let metadata_at = |path: &Path| {
            Ok(if path.starts_with(root) {
                writable.clone()
            } else {
                protected.clone()
            })
        };
        assert!(validate_controller_lock_path_with(lock, None, &metadata_at).is_err());
        assert!(validate_controller_lock_path_with(lock, Some(root), &metadata_at).is_ok());
        assert!(validate_controller_lock_path_with(
            lock,
            Some(Path::new("/home/me/state/")),
            &metadata_at,
        )
        .is_ok());
        let error = validate_controller_lock_path_with(lock, Some(root), &|_| Ok(writable.clone()))
            .unwrap_err();
        assert!(error.to_string().contains("/home/me:"));
        assert!(error
            .to_string()
            .contains("writable by group or other users"));
    }

    // T37 (found live 2026-10-03): a lock under a directory others may write
    // is refused naming that directory and the rule, not a bare "unsafe path".
    #[test]
    fn an_unsafe_lock_path_names_the_directory_and_the_rule() {
        let root = tempfile::tempdir_in(std::env::var_os("HOME").unwrap_or_default()).unwrap();
        let shared = root.path().join("shared");
        let state = shared.join("state");
        std::fs::create_dir_all(&state).unwrap();
        std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::set_permissions(&state, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::set_permissions(&shared, std::fs::Permissions::from_mode(0o775)).unwrap();
        let error = ControllerLock::acquire(&state.join("controller.lock"))
            .err()
            .expect("refused");
        let text = error.to_string();
        assert!(text.contains(&shared.display().to_string()), "{text}");
        assert!(
            text.contains("writable by group or other users (mode 775)"),
            "{text}"
        );
        std::fs::set_permissions(&shared, std::fs::Permissions::from_mode(0o755)).unwrap();
        ControllerLock::acquire(&state.join("controller.lock")).expect("a private path locks");
    }
}
