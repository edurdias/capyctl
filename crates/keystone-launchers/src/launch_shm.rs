//! ADR 0033 A5: the shared memory an LMCache launch's engines leave behind.
//!
//! Found live on host A (SGLang 0.5.22 and vLLM 0.32.0 with LMCache 0.5.6):
//! with the LMCache connector on, an engine process (SGLang's scheduler,
//! vLLM's engine core) makes the CUDA driver file
//! `cuda.shm.<uid hex>.<pid hex>.1`, which the launch's LMCache server maps
//! through CUDA IPC, so the engine's own cleanup rightly leaves it while the
//! server runs, and a `torch_<pid>_<n>_<n>` file that vLLM never removes. A
//! `restart_only` park keeps the server; once the server's verified stop ended
//! its hold, nothing removed either file. Without LMCache neither is made.
//!
//! SPEC §13.2: ownership is evidence, never a name pattern alone. A file is
//! removed only after a verified stop of an LMCache launch's groups, when its
//! name carries the pid of an engine process the stop recorded and proved
//! gone, it is still the same file (device and inode) as when first seen, a
//! regular file owned by this user with no group or other access, and no live
//! process this user can inspect holds it. The launch's own processes are all
//! proven gone by then; a process that hides its mappings could only have
//! opened the file by name. A file the stopped engine left that a live process
//! still holds (its server, through a restart-park) is recorded at first
//! sighting with its holders, as the SGLang entry's watch records, and removed
//! by the same rules after the verified stop of a server that was one of them.
//!
//! That record is kept in this process's memory: a role restarted between a
//! restart-park and the server's stop keeps nothing, and leaves those files.

use std::collections::{HashMap, HashSet};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use keystone_domain::completion::ProcessIdentity;

/// A file as the kernel names it: (device, inode).
type FileKey = (u64, u64);

/// A process that held a file, as `/proc` named it then: pid and start ticks
/// (0 when they could not be read; never a recorded identity's).
type Holder = (u32, u64);

/// A file an engine's verified stop left held by a live process.
struct Deferred {
    path: PathBuf,
    key: FileKey,
    holders: Vec<Holder>,
}

/// Every such file this process has seen and not yet settled.
static DEFERRED: Mutex<Vec<Deferred>> = Mutex::new(Vec::new());

/// Once a stop of an LMCache launch's groups has proven every identity of
/// `identities` gone: remove the files named for its exited engine processes
/// and, when it stopped a server, the files earlier engine stops recorded as
/// held by that server, each one nothing holds now. A file a live process
/// still holds after a stop of the engine alone (a restart-park) is recorded
/// with its holders instead.
pub(crate) fn after_verified_stop(root: &Path, identities: &[ProcessIdentity]) {
    let Some(prefix) = prefix(root) else {
        return;
    };
    let servers: Vec<_> = identities
        .iter()
        .filter(|identity| identity.is_lmcache())
        .collect();
    // ADR 0034: CPU wrappers may be created by either owned group.
    let mut candidates = engine_files(root, &identities.iter().collect::<Vec<_>>());
    if !servers.is_empty() {
        let stopped: HashSet<Holder> = servers
            .iter()
            .map(|server| (server.pid, server.start_ticks))
            .collect();
        lock().retain(|record| {
            if record.holders.iter().any(|holder| stopped.contains(holder)) {
                candidates.push((record.path.clone(), record.key));
                return false;
            }
            // A record whose file is gone or replaced settles nothing.
            private_key(&record.path) == Some(record.key)
        });
    }
    if candidates.is_empty() {
        return;
    }
    let targets = candidates.iter().map(|(_, key)| *key).collect();
    let Some(holding) = holders(&prefix, &targets) else {
        return;
    };
    let mut deferred = Vec::new();
    for (path, key) in candidates {
        if private_key(&path) != Some(key) {
            continue;
        }
        if let Some(holders) = holding.get(&key) {
            if servers.is_empty() {
                deferred.push(Deferred {
                    path,
                    key,
                    holders: holders.clone(),
                });
            }
            continue;
        }
        match std::fs::remove_file(&path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => keystone_domain::role_log::notice(
                keystone_domain::role_log::Level::Warning,
                &format!(
                    "the shared-memory file {} a stopped engine left was not removed: {error}",
                    path.display()
                ),
            ),
        }
    }
    lock().extend(deferred);
}

fn lock() -> std::sync::MutexGuard<'static, Vec<Deferred>> {
    DEFERRED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The files in `root` named for one of `engines`' pids, each a private
/// regular file of this user.
fn engine_files(root: &Path, engines: &[&ProcessIdentity]) -> Vec<(PathBuf, FileKey)> {
    if engines.is_empty() {
        return Vec::new();
    }
    let uid = nix::unistd::geteuid().as_raw();
    let pids: HashSet<u32> = engines.iter().map(|identity| identity.pid).collect();
    let Ok(entries) = std::fs::read_dir(root) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter(|entry| {
            entry
                .file_name()
                .to_str()
                .and_then(|name| creator(name, uid))
                .is_some_and(|pid| {
                    pids.contains(&pid)
                        && !crate::subreaper::proc_stat(pid).is_some_and(|stat| !stat.exited())
                })
        })
        .filter_map(|entry| {
            let path = entry.path();
            private_key(&path).map(|key| (path, key))
        })
        .collect()
}

/// The pid a file's name says created it: the CUDA driver's
/// `cuda.shm.<uid hex>.<pid hex>.1` for this `uid`, or torch's
/// `torch_<pid>_<n>_<n>`. Only the exact form either writes is read.
fn creator(name: &str, uid: u32) -> Option<u32> {
    if let Some(pid) = name
        .strip_prefix(&format!("cuda.shm.{uid:x}."))
        .and_then(|rest| rest.strip_suffix(".1"))
    {
        let parsed = u32::from_str_radix(pid, 16).ok()?;
        return (format!("{parsed:x}") == pid).then_some(parsed);
    }
    let (rest, counters) = if let Some(rest) = name.strip_prefix("lmcache_kv_") {
        (rest, 1)
    } else {
        (name.strip_prefix("torch_")?, 2)
    };
    let mut parts = rest.split('_');
    let pid = parts.next()?;
    for _ in 0..counters {
        let part = parts.next()?;
        if part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
    }
    if parts.next().is_some() {
        return None;
    }
    let parsed: u32 = pid.parse().ok()?;
    (parsed.to_string() == pid).then_some(parsed)
}

/// (device, inode) of a regular file (never followed through a symlink) this
/// user owns with no group or other access.
fn private_key(path: &Path) -> Option<FileKey> {
    let metadata = owned_metadata(path, nix::unistd::geteuid().as_raw())?;
    (metadata.file_type().is_file() && metadata.mode() & 0o077 == 0)
        .then(|| (metadata.dev(), metadata.ino()))
}

fn owned_metadata(path: &Path, uid: u32) -> Option<std::fs::Metadata> {
    let metadata = std::fs::symlink_metadata(path).ok()?;
    (metadata.uid() == uid).then_some(metadata)
}

/// `root` resolved (mappings and descriptors name the resolved path), with a
/// trailing slash.
fn prefix(root: &Path) -> Option<String> {
    let resolved = std::fs::canonicalize(root).ok()?;
    Some(format!("{}/", resolved.to_str()?.trim_end_matches('/')))
}

/// The files under `prefix` process `pid` has mapped or open; nothing when
/// `/proc` does not show them.
fn held(pid: u32, prefix: &str) -> Vec<FileKey> {
    let base = format!("/proc/{pid}");
    let mut keys = Vec::new();
    if let Ok(maps) = std::fs::read_to_string(format!("{base}/maps")) {
        for line in maps.lines() {
            // address perms offset dev inode path
            let fields: Vec<&str> = line.split_ascii_whitespace().take(6).collect();
            let &[_, _, _, dev, inode, path] = fields.as_slice() else {
                continue;
            };
            if !path.starts_with(prefix) {
                continue;
            }
            let device = dev.split_once(':').and_then(|(major, minor)| {
                Some(nix::sys::stat::makedev(
                    u64::from_str_radix(major, 16).ok()?,
                    u64::from_str_radix(minor, 16).ok()?,
                ))
            });
            if let (Some(device), Ok(inode)) = (device, inode.parse()) {
                keys.push((device, inode));
            }
        }
    }
    if let Ok(descriptors) = std::fs::read_dir(format!("{base}/fd")) {
        for descriptor in descriptors.flatten() {
            let path = descriptor.path();
            let opens = std::fs::read_link(&path)
                .ok()
                .and_then(|target| target.to_str().map(|t| t.starts_with(prefix)))
                .unwrap_or(false);
            if !opens {
                continue;
            }
            if let Ok(metadata) = std::fs::metadata(&path) {
                keys.push((metadata.dev(), metadata.ino()));
            }
        }
    }
    keys
}

/// Every live process that holds one of `targets`; `None` when `/proc` cannot
/// be listed (then nothing is known unheld).
fn holders(prefix: &str, targets: &HashSet<FileKey>) -> Option<HashMap<FileKey, Vec<Holder>>> {
    let mut found: HashMap<FileKey, Vec<Holder>> = HashMap::new();
    for entry in std::fs::read_dir("/proc").ok()?.flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<u32>().ok())
        else {
            continue;
        };
        let keys: HashSet<FileKey> = held(pid, prefix)
            .into_iter()
            .filter(|key| targets.contains(key))
            .collect();
        if keys.is_empty() {
            continue;
        }
        let ticks = crate::subreaper::proc_stat(pid).map_or(0, |stat| stat.start_ticks);
        for key in keys {
            found.entry(key).or_default().push((pid, ticks));
        }
    }
    Some(found)
}

/// ADR 0034 / SPEC §13.2: only the exact allocated port's socket, owned by
/// this uid, observed before stopping its recorded server.
pub(crate) fn fd_socket(root: &Path, port: u16) -> Option<(PathBuf, FileKey)> {
    use std::os::unix::fs::FileTypeExt;
    let path = root.join(format!("lmcache_fd_{port}.sock"));
    let metadata = owned_metadata(&path, nix::unistd::geteuid().as_raw())?;
    metadata
        .file_type()
        .is_socket()
        .then(|| (path, (metadata.dev(), metadata.ino())))
}

/// A bound socket appears in the kernel table even when its owner is not
/// listening or is another user. Visibility failure is not absence.
pub(crate) fn remove_fd_socket(path: &Path, key: FileKey) {
    let Ok(table) = std::fs::read_to_string("/proc/net/unix") else {
        return;
    };
    let Some(name) = path.to_str() else {
        return;
    };
    if table
        .lines()
        .any(|line| line.split_whitespace().nth(7) == Some(name))
    {
        return;
    }
    let Some(port) = path
        .file_name()
        .and_then(|name| name.to_str())
        .and_then(|name| name.strip_prefix("lmcache_fd_"))
        .and_then(|name| name.strip_suffix(".sock"))
        .and_then(|port| port.parse().ok())
    else {
        return;
    };
    if fd_socket(path.parent().unwrap_or(Path::new("")), port)
        .is_some_and(|(_, current)| current == key)
    {
        if let Err(error) = std::fs::remove_file(path) {
            if error.kind() != std::io::ErrorKind::NotFound {
                keystone_domain::role_log::notice(
                    keystone_domain::role_log::Level::Warning,
                    &format!("a stopped LMCache server's FD socket was not removed: {error}"),
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::creator;

    // T45 (ADR 0033 A5): only the exact names the CUDA driver and torch write
    // name a creator, and only the CUDA driver's for this uid.
    #[test]
    fn only_the_exact_driver_and_torch_names_carry_a_creator() {
        assert_eq!(creator("cuda.shm.3e8.6fca.1", 0x3e8), Some(0x6fca));
        assert_eq!(creator("torch_28618_2793364754_0", 0x3e8), Some(28618));
        assert_eq!(creator("lmcache_kv_28618_0", 0x3e8), Some(28618));
        for name in [
            "cuda.shm.3e9.6fca.1",
            "cuda.shm.3e8.06fca.1",
            "cuda.shm.3e8.6FCA.1",
            "cuda.shm.3e8.6fca.2",
            "cuda.shm.3e8..1",
            "torch_028618_1_0",
            "torch_28618_1",
            "torch_28618_1_0_0",
            "torch_28618_x_0",
            "torch__1_0",
            "lmcache_kv_028618_0",
            "lmcache_kv_28618_",
            "lmcache_kv_28618_x",
            "lmcache_kv_28618_0_extra",
            "lmcache_kv__0",
            "sglang_loads_c3ddbf4a3e2e_84b4f33a.shm",
        ] {
            assert_eq!(creator(name, 0x3e8), None, "{name}");
        }
    }
}

#[cfg(test)]
mod fd_tests {
    use super::*;
    use std::os::unix::net::UnixListener;

    // T45 T12 (ADR 0034): even an allocated name is retained while bound,
    // and replacement, symlink and ordinary-file names are not authority.
    #[test]
    fn fd_socket_requires_ownership_type_identity_and_absence() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("lmcache_fd_41001.sock");
        let listener = UnixListener::bind(&path).unwrap();
        let (_, key) = fd_socket(root.path(), 41001).unwrap();
        remove_fd_socket(&path, key);
        assert!(path.exists());
        drop(listener);
        std::fs::remove_file(&path).unwrap();
        let replacement = UnixListener::bind(&path).unwrap();
        remove_fd_socket(&path, key);
        assert!(path.exists());
        drop(replacement);
        std::fs::remove_file(&path).unwrap();
        std::fs::write(&path, b"not a socket").unwrap();
        assert!(fd_socket(root.path(), 41001).is_none());
        std::fs::remove_file(&path).unwrap();
        std::os::unix::fs::symlink("missing", &path).unwrap();
        assert!(fd_socket(root.path(), 41001).is_none());
    }
}

#[cfg(test)]
mod ownership_tests {
    use super::*;
    use std::os::unix::net::UnixListener;

    // T45 (SPEC §13.2): real artifacts of a different uid are rejected.
    // Select the inspecting uid explicitly so this runs without privilege.
    #[test]
    fn cpu_segment_and_socket_require_the_inspecting_uid() {
        let root = tempfile::tempdir().unwrap();
        let file = root.path().join("lmcache_kv_123_0");
        std::fs::write(&file, b"kv").unwrap();
        let socket = root.path().join("lmcache_fd_41000.sock");
        let _listener = UnixListener::bind(&socket).unwrap();
        let uid = nix::unistd::geteuid().as_raw();
        for path in [&file, &socket] {
            assert!(owned_metadata(path, uid).is_some());
            assert!(owned_metadata(path, uid + 1).is_none());
            assert!(path.exists());
        }
    }

    // T45 T12: an embedded recorded pid is not permission to remove a
    // segment when that pid is currently alive (including reuse).
    #[test]
    fn a_live_creator_is_not_a_cleanup_candidate() {
        use std::os::unix::fs::OpenOptionsExt;
        let root = tempfile::tempdir().unwrap();
        let pid = std::process::id();
        let path = root.path().join(format!("lmcache_kv_{pid}_0"));
        std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&path)
            .unwrap();
        let identity = ProcessIdentity {
            role: "api".into(),
            pid,
            boot_id: String::new(),
            start_ticks: 0,
        };
        assert!(engine_files(root.path(), &[&identity]).is_empty());
        assert!(path.exists());
    }
}
