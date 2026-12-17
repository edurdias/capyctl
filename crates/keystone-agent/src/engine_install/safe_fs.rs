//! SPEC §4.2, ADR 0044 §4 and engine-install design §§A/F: receipt-owned
//! operations stay descriptor-relative and never traverse a symbolic link.

use std::ffi::{CStr, CString, OsStr};
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::{
    atomic::{AtomicBool, AtomicU64, Ordering},
    Arc,
};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

const MAX_DEPTH: usize = 64;
const MAX_ENTRIES: usize = 1_000_000;
const MAX_METADATA_BYTES: usize = 64 * 1024 * 1024;
const MAX_FILE_BYTES: u64 = 1 << 40;
const MAX_LINK_BYTES: usize = 64 * 1024;
static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

#[derive(Debug)]
pub(crate) struct Directory(File);

#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub(super) struct DirectoryId {
    pub(super) device: libc::dev_t,
    inode: libc::ino_t,
    /// Null means no birth time was available; older hosts omitted the field.
    birth_time: Option<BirthTime>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
struct BirthTime {
    seconds: i64,
    nanoseconds: u32,
}

impl DirectoryId {
    pub(super) fn matches(self, current: Self) -> bool {
        self.device == current.device && self.same_inode_and_birth(current)
    }

    pub(super) fn same_inode_and_birth(self, current: Self) -> bool {
        self.inode == current.inode
            && (self.birth_time.is_none() || self.birth_time == current.birth_time)
    }
}

#[derive(Debug, thiserror::Error)]
#[error("uninstall_mount_boundary: a mounted filesystem is not part of this installation")]
pub(super) struct MountBoundary;

/// SPEC §4.2 / ADR 0044 §4: blocking work retains the operation lock and
/// observes the same cancellation marker and wall-clock deadline as processes.
pub(super) struct Control {
    pub dir: Directory,
    cancel: Arc<AtomicBool>,
    deadline: Instant,
    _lease: Option<Arc<nix::fcntl::Flock<File>>>,
}
impl Control {
    pub fn new(
        dir: &Directory,
        cancel: Arc<AtomicBool>,
        deadline: Instant,
        lease: Option<Arc<nix::fcntl::Flock<File>>>,
    ) -> io::Result<Self> {
        Ok(Self {
            dir: dir.try_clone()?,
            cancel,
            deadline,
            _lease: lease,
        })
    }

    pub fn check(&self) -> io::Result<()> {
        if self.cancel.load(Ordering::Acquire)
            || self.dir.open_file(Path::new("cancel.request")).is_ok()
        {
            return Err(io::Error::other("cancelled"));
        }
        if Instant::now() >= self.deadline {
            return Err(io::Error::other("timeout"));
        }
        Ok(())
    }
}

/// Symlinks contribute their textual target, never the target's contents/hash.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    pub path: String,
    pub bytes: u64,
    pub sha256: Option<String>,
    pub symlink: Option<String>,
}

impl Directory {
    pub(super) fn identity(&self) -> io::Result<DirectoryId> {
        let st = stat_file(&self.0)?;
        // SAFETY: statx accepts zero-initialized output. The descriptor and
        // the terminated empty path stay live across the call.
        let mut extended: libc::statx = unsafe { std::mem::zeroed() };
        let result = unsafe {
            libc::statx(
                self.0.as_raw_fd(),
                c"".as_ptr(),
                libc::AT_EMPTY_PATH,
                libc::STATX_BTIME,
                &mut extended,
            )
        };
        let birth_time = if result == 0 {
            let t = extended.stx_btime;
            (extended.stx_mask & libc::STATX_BTIME != 0).then_some(BirthTime {
                seconds: t.tv_sec,
                nanoseconds: t.tv_nsec,
            })
        } else {
            let e = io::Error::last_os_error();
            match e.raw_os_error() {
                Some(libc::ENOSYS | libc::EOPNOTSUPP) => None,
                _ => return Err(e),
            }
        };
        Ok(DirectoryId {
            device: st.st_dev,
            inode: st.st_ino,
            birth_time,
        })
    }

    pub(super) fn absent(&self, relative: &Path) -> io::Result<bool> {
        let (parent, name) = self.parent(relative)?;
        match stat_at(&parent, &name) {
            Ok(_) => Ok(false),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(true),
            Err(e) => Err(e),
        }
    }

    pub(super) fn try_clone(&self) -> io::Result<Self> {
        self.0.try_clone().map(Self)
    }

    pub(super) fn open_directory(&self, relative: &Path) -> io::Result<Self> {
        let (parent, name) = self.parent(relative)?;
        let directory = open_dir(&parent, &name)?;
        check_private(&directory)?;
        Ok(Self(directory))
    }

    /// Opens every ancestor separately with O_NOFOLLOW, then verifies the root.
    pub(crate) fn open(path: &Path) -> io::Result<Self> {
        let (mut directory, names) = root_parent(path)?;
        for name in names {
            directory = open_dir(&directory, &name)?;
        }
        check_private(&directory)?;
        Ok(Self(directory))
    }

    /// Creates only the final directory; ancestors must already exist.
    #[cfg(test)]
    pub(super) fn create(path: &Path) -> io::Result<Self> {
        let (mut parent, mut names) = root_parent(path)?;
        let name = names
            .pop()
            .ok_or_else(|| invalid("missing receipt directory name"))?;
        for component in names {
            parent = open_dir(&parent, &component)?;
        }
        mkdir(&parent, &name)?;
        let directory = open_dir(&parent, &name)?;
        check_private(&directory)?;
        directory.set_permissions(std::fs::Permissions::from_mode(0o700))?;
        check_private(&directory)?;
        parent.sync_all()?;
        Ok(Self(directory))
    }

    /// Creates missing ancestors without ever following a symbolic link.
    pub(super) fn create_all(path: &Path) -> io::Result<Self> {
        let (mut directory, names) = root_parent(path)?;
        for name in names {
            match mkdir(&directory, &name) {
                Ok(()) => directory.sync_all()?,
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error),
            }
            directory = open_dir(&directory, &name)?;
        }
        check_private(&directory)?;
        Ok(Self(directory))
    }

    /// Creates missing components as private directories; existing directories
    /// may have ordinary venv permissions, but may never be symlinks.
    pub(super) fn create_dir(&self, relative: &Path) -> io::Result<()> {
        let names = relative_names(relative)?;
        let mut directory = self.0.try_clone()?;
        for name in names {
            match mkdir(&directory, &name) {
                Ok(()) => directory.sync_all()?,
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error),
            }
            directory = open_dir(&directory, &name)?;
        }
        Ok(())
    }

    /// A complete mode-0600 file is synced and atomically renamed into place.
    pub(super) fn write(&self, relative: &Path, bytes: &[u8]) -> io::Result<()> {
        self.write_stream(relative, bytes, bytes.len() as u64)
            .map(|_| ())
    }

    /// Streams through bounded scratch storage; over-limit/error output is not
    /// published and leaves any existing destination intact.
    pub(super) fn write_stream(
        &self,
        relative: &Path,
        mut reader: impl Read,
        limit: u64,
    ) -> io::Result<u64> {
        self.write_stream_controlled(relative, &mut reader, limit, &|| Ok(()))
    }

    pub(super) fn write_stream_controlled(
        &self,
        relative: &Path,
        mut reader: impl Read,
        limit: u64,
        check: &dyn Fn() -> io::Result<()>,
    ) -> io::Result<u64> {
        check()?;
        self.write_atomic(relative, |file| {
            let mut buffer = [0_u8; 64 * 1024];
            let mut bytes = 0_u64;
            loop {
                check()?;
                let length = match reader.read(&mut buffer) {
                    Ok(length) => length,
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                    Err(error) => return Err(error),
                };
                if length == 0 {
                    break;
                }
                bytes = bytes
                    .checked_add(length as u64)
                    .ok_or_else(|| invalid("receipt stream exceeds write limit"))?;
                if bytes > limit {
                    return Err(invalid("receipt stream exceeds write limit"));
                }
                file.write_all(&buffer[..length])?;
            }
            check()?;
            Ok(bytes)
        })
    }

    pub(super) fn write_json(&self, relative: &Path, value: &impl Serialize) -> io::Result<()> {
        self.write_atomic(relative, |file| {
            let mut writer = io::BufWriter::new(file);
            serde_json::to_writer(&mut writer, value)?;
            writer.flush()
        })
    }

    fn write_atomic<T>(
        &self,
        relative: &Path,
        write: impl FnOnce(&mut File) -> io::Result<T>,
    ) -> io::Result<T> {
        let (parent, name) = self.parent(relative)?;
        match stat_at(&parent, &name) {
            Ok(stat) if kind(&stat) == libc::S_IFREG => {}
            Ok(_) => return Err(invalid("atomic file destination is not a regular file")),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        let mut temporary = None;
        for _ in 0..128 {
            let sequence = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
            let candidate = CString::new(format!(".receipt-{}-{sequence}.tmp", std::process::id()))
                .expect("temporary name has no NUL");
            match open_at(
                &parent,
                &candidate,
                libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL,
                0o600,
            ) {
                Ok(file) => {
                    temporary = Some((candidate, file));
                    break;
                }
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error),
            }
        }
        let (temporary, mut file) = temporary.ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::AlreadyExists,
                "receipt temporary names exhausted",
            )
        })?;
        let result = (|| {
            file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
            let value = write(&mut file)?;
            file.sync_all()?;
            // SAFETY: both names are terminated and parent remains open.
            if unsafe {
                libc::renameat(
                    parent.as_raw_fd(),
                    temporary.as_ptr(),
                    parent.as_raw_fd(),
                    name.as_ptr(),
                )
            } != 0
            {
                return Err(io::Error::last_os_error());
            }
            parent.sync_all()?;
            Ok(value)
        })();
        // On failure before rename, discard only our descriptor-relative name.
        if result.is_err() {
            let _ = unlink(&parent, &temporary, false);
        }
        result
    }

    /// Opens an existing regular file without following any path component.
    pub(crate) fn open_file(&self, relative: &Path) -> io::Result<File> {
        let (parent, name) = self.parent(relative)?;
        open_regular(&parent, &name)
    }

    /// Existing upload chunks are written in place, never through a symlink.
    pub(super) fn open_file_write(&self, relative: &Path) -> io::Result<File> {
        let (parent, name) = self.parent(relative)?;
        let before = stat_at(&parent, &name)?;
        if kind(&before) != libc::S_IFREG {
            return Err(invalid("receipt entry is not a regular file"));
        }
        let file = open_at(&parent, &name, libc::O_RDWR, 0)?;
        if !unchanged(&before, &stat_file(&file)?) {
            return Err(invalid("receipt entry changed while opening"));
        }
        Ok(file)
    }

    /// Exclusive provider output. The caller owns streaming, syncing, limits
    /// and verification before treating these bytes as a completed artifact.
    pub(super) fn create_new_file(&self, relative: &Path) -> io::Result<File> {
        let (parent, name) = self.parent(relative)?;
        let file = open_at(
            &parent,
            &name,
            libc::O_RDWR | libc::O_CREAT | libc::O_EXCL,
            0o600,
        )?;
        if let Err(error) = file.set_permissions(std::fs::Permissions::from_mode(0o600)) {
            let _ = unlink(&parent, &name, false);
            return Err(error);
        }
        Ok(file)
    }

    pub(crate) fn read(&self, relative: &Path, limit: u64) -> io::Result<Vec<u8>> {
        self.read_controlled(relative, limit, &|| Ok(()))
    }

    pub(crate) fn read_controlled(
        &self,
        relative: &Path,
        limit: u64,
        check: &dyn Fn() -> io::Result<()>,
    ) -> io::Result<Vec<u8>> {
        check()?;
        let (parent, name) = self.parent(relative)?;
        let mut file = open_regular(&parent, &name)?;
        let before = stat_file(&file)?;
        if size(&before)? > limit {
            return Err(invalid("receipt file exceeds read limit"));
        }
        let mut bytes = Vec::new();
        loop {
            check()?;
            let start = bytes.len();
            Read::by_ref(&mut file)
                .take(64 * 1024)
                .read_to_end(&mut bytes)?;
            if bytes.len() == start {
                break;
            }
            if bytes.len() as u64 > limit {
                return Err(invalid("receipt file exceeds read limit"));
            }
        }
        if !unchanged(&before, &stat_file(&file)?) || bytes.len() as u64 != size(&before)? {
            return Err(invalid("receipt file changed while reading"));
        }
        Ok(bytes)
    }

    /// The caller must have verified worker exit before removing its output
    /// (ADR 0044 §4). A planted symlink is unlinked, never descended into.
    pub(super) fn remove(&self, relative: &Path) -> io::Result<()> {
        let (parent, name) = self.parent(relative)?;
        remove_at(&parent, &name, 1, &mut Budget::default())?;
        parent.sync_all()
    }

    pub(super) fn remove_file_if_present(&self, relative: &Path) -> io::Result<()> {
        let (parent, name) = self.parent(relative)?;
        match unlink(&parent, &name, false) {
            Ok(()) => parent.sync_all(),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error),
        }
    }

    pub(super) fn remove_installation(
        &self,
        relative: &Path,
        installed: &Directory,
    ) -> io::Result<()> {
        let (parent, name) = self.parent(relative)?;
        let id = stat_file(&installed.0)?;
        let mut budget = Budget {
            device: Some(id.st_dev),
            ..Budget::default()
        };
        // Keep the verified root descriptor through unlink, even when the job's
        // own lock and receipt are among the first entries to be removed.
        remove_directory(&parent, &name, &installed.0, &id, 0, &mut budget)?;
        parent.sync_all()
    }

    /// Only unreferenced transfer scratch may expire. Immutable operation
    /// inputs live elsewhere and are never visited here (ADR 0044 §4).
    pub(super) fn prune_expired(&self, relative: &Path, age: Duration) -> io::Result<()> {
        let (parent, name) = self.parent(relative)?;
        let directory = open_dir(&parent, &name)?;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let mut budget = Budget::staging();
        visit(&directory, |name| {
            budget.entry(name.to_bytes().len(), 1)?;
            let stat = stat_at(&directory, name)?;
            if kind(&stat) == libc::S_IFREG
                && stat.st_mtime >= 0
                && now.saturating_sub(stat.st_mtime as u64) >= age.as_secs()
            {
                unlink(&directory, name, false)?;
            }
            Ok(())
        })?;
        directory.sync_all()
    }

    /// Uninstall consent is a bounded size/path inventory, never a content hash.
    pub(super) fn metadata_entries(&self, recorded: usize) -> io::Result<Vec<Entry>> {
        let mut entries = Vec::new();
        manifest(
            &self.0,
            "",
            0,
            &mut Budget {
                device: Some(stat_file(&self.0)?.st_dev),
                ..Budget::inventory(recorded)
            },
            &mut entries,
            false,
            false,
        )?;
        entries.sort_unstable_by(|left, right| left.path.cmp(&right.path));
        Ok(entries)
    }

    pub(super) fn entries_under(
        &self,
        relative: &Path,
        ignore_git: bool,
        hash_files: bool,
    ) -> io::Result<Vec<Entry>> {
        self.entries_under_controlled(relative, ignore_git, hash_files, &|| Ok(()))
    }

    pub(super) fn entries_under_controlled(
        &self,
        relative: &Path,
        ignore_git: bool,
        hash_files: bool,
        check: &dyn Fn() -> io::Result<()>,
    ) -> io::Result<Vec<Entry>> {
        check()?;
        let (parent, name) = self.parent(relative)?;
        let directory = open_dir(&parent, &name)?;
        let prefix = relative
            .to_str()
            .ok_or_else(|| invalid("receipt path is not UTF-8"))?;
        let mut entries = Vec::new();
        manifest(
            &directory,
            prefix,
            0,
            &mut Budget {
                control: Some(check),
                ..Budget::default()
            },
            &mut entries,
            ignore_git,
            hash_files,
        )?;
        entries.sort_unstable_by(|left, right| left.path.cmp(&right.path));
        check()?;
        Ok(entries)
    }

    /// Disk accounting does not hash or allocate a file manifest.
    pub(super) fn disk_bytes(&self) -> io::Result<u64> {
        usage(&self.0, 0, &mut Budget::default())
    }

    pub(super) fn disk_bytes_controlled(
        &self,
        check: &dyn Fn() -> io::Result<()>,
    ) -> io::Result<u64> {
        check()?;
        usage(
            &self.0,
            0,
            &mut Budget {
                control: Some(check),
                ..Budget::default()
            },
        )
    }

    fn parent(&self, path: &Path) -> io::Result<(File, CString)> {
        let mut names = relative_names(path)?;
        let name = names.pop().expect("relative paths are nonempty");
        let mut parent = self.0.try_clone()?;
        for component in names {
            parent = open_dir(&parent, &component)?;
        }
        Ok((parent, name))
    }
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn names(bytes: &[u8]) -> io::Result<Vec<CString>> {
    let mut result = Vec::new();
    for name in bytes.split(|byte| *byte == b'/') {
        if name.is_empty() || name == b"." || name == b".." {
            return Err(invalid(
                "receipt path contains an empty, dot or parent component",
            ));
        }
        result.push(CString::new(name).map_err(|_| invalid("receipt path contains NUL"))?);
        if result.len() > MAX_DEPTH {
            return Err(invalid("receipt path exceeds depth limit"));
        }
    }
    Ok(result)
}

fn relative_names(path: &Path) -> io::Result<Vec<CString>> {
    if path.is_absolute() {
        return Err(invalid("receipt path must be relative"));
    }
    names(path.as_os_str().as_bytes())
}

fn root_parent(path: &Path) -> io::Result<(File, Vec<CString>)> {
    let bytes = path.as_os_str().as_bytes();
    let (anchor, remainder) = if let Some(remainder) = bytes.strip_prefix(b"/") {
        (c"/", remainder)
    } else {
        (c".", bytes)
    };
    let names = names(remainder)?;
    // SAFETY: anchor is terminated; the returned descriptor is newly owned.
    let fd = unsafe {
        libc::open(
            anchor.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC | libc::O_NOFOLLOW,
        )
    };
    Ok((owned(fd)?, names))
}

fn owned(fd: RawFd) -> io::Result<File> {
    if fd < 0 {
        Err(io::Error::last_os_error())
    } else {
        // SAFETY: every caller passes a newly opened, unowned descriptor.
        Ok(unsafe { File::from_raw_fd(fd) })
    }
}

fn open_at(parent: &File, name: &CStr, flags: libc::c_int, mode: libc::mode_t) -> io::Result<File> {
    // O_NONBLOCK prevents a malicious FIFO from hanging before fstat rejects it.
    // SAFETY: the descriptor is live and name is terminated.
    owned(unsafe {
        libc::openat(
            parent.as_raw_fd(),
            name.as_ptr(),
            flags | libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK,
            mode,
        )
    })
}

fn open_dir(parent: &File, name: &CStr) -> io::Result<File> {
    open_at(parent, name, libc::O_RDONLY | libc::O_DIRECTORY, 0)
}

fn open_regular(parent: &File, name: &CStr) -> io::Result<File> {
    let before = stat_at(parent, name)?;
    if kind(&before) != libc::S_IFREG {
        return Err(invalid("receipt entry is not a regular file"));
    }
    let file = open_at(parent, name, libc::O_RDONLY, 0)?;
    if !unchanged(&before, &stat_file(&file)?) {
        return Err(invalid("receipt entry changed while opening"));
    }
    Ok(file)
}

fn mkdir(parent: &File, name: &CStr) -> io::Result<()> {
    // SAFETY: parent is live and name is terminated.
    if unsafe { libc::mkdirat(parent.as_raw_fd(), name.as_ptr(), 0o700) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // The umask can only clear bits; the exact mode must not depend on it.
    open_dir(parent, name)?.set_permissions(std::fs::Permissions::from_mode(0o700))
}

fn check_private(directory: &File) -> io::Result<()> {
    let stat = stat_file(directory)?;
    // SAFETY: geteuid has no preconditions.
    let uid = unsafe { libc::geteuid() };
    if kind(&stat) != libc::S_IFDIR || stat.st_uid != uid || stat.st_mode & 0o077 != 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "receipt directory must be owned by the effective user and private (0700)",
        ));
    }
    Ok(())
}

fn stat_file(file: &File) -> io::Result<libc::stat> {
    // SAFETY: zeroed storage is valid for stat, and file is live.
    let mut stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(file.as_raw_fd(), &mut stat) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(stat)
}

fn stat_at(parent: &File, name: &CStr) -> io::Result<libc::stat> {
    // SAFETY: zeroed storage is valid for stat; descriptor/name remain live.
    let mut stat = unsafe { std::mem::zeroed() };
    if unsafe {
        libc::fstatat(
            parent.as_raw_fd(),
            name.as_ptr(),
            &mut stat,
            libc::AT_SYMLINK_NOFOLLOW,
        )
    } != 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(stat)
}

fn kind(stat: &libc::stat) -> libc::mode_t {
    stat.st_mode & libc::S_IFMT
}

fn size(stat: &libc::stat) -> io::Result<u64> {
    stat.st_size
        .try_into()
        .map_err(|_| invalid("receipt entry has negative size"))
}

// While the original descriptor is held open its inode cannot be recycled.
fn same_inode(before: &libc::stat, after: &libc::stat) -> bool {
    before.st_dev == after.st_dev && before.st_ino == after.st_ino
}

fn unchanged(before: &libc::stat, after: &libc::stat) -> bool {
    same_inode(before, after)
        && before.st_mode == after.st_mode
        && before.st_size == after.st_size
        && before.st_mtime == after.st_mtime
        && before.st_ctime == after.st_ctime
}

#[derive(Debug, thiserror::Error)]
#[error("{resource}: observed {observed}, limit {limit}")]
pub(super) struct TraversalLimit {
    resource: &'static str,
    observed: u64,
    limit: u64,
}

enum TimedWalk {
    Staging(Instant),
    Uninstall { start: Instant, recorded: usize },
}

#[derive(Default)]
struct Budget<'a> {
    entries: usize,
    metadata: usize,
    bytes: u64,
    device: Option<libc::dev_t>,
    timed: Option<TimedWalk>,
    control: Option<&'a dyn Fn() -> io::Result<()>>,
}

impl Budget<'_> {
    fn staging() -> Self {
        Self {
            timed: Some(TimedWalk::Staging(Instant::now() + Duration::from_secs(5))),
            ..Self::default()
        }
    }

    fn inventory(recorded: usize) -> Self {
        Self {
            timed: Some(TimedWalk::Uninstall {
                start: Instant::now(),
                recorded: recorded.min(MAX_ENTRIES),
            }),
            ..Self::default()
        }
    }

    fn limit(resource: &'static str, observed: u64, limit: u64) -> io::Result<()> {
        if observed > limit {
            Err(io::Error::new(
                io::ErrorKind::InvalidData,
                TraversalLimit {
                    resource,
                    observed,
                    limit,
                },
            ))
        } else {
            Ok(())
        }
    }

    fn entry(&mut self, name_bytes: usize, depth: usize) -> io::Result<()> {
        self.check()?;
        self.entries += 1;
        match self.timed {
            Some(TimedWalk::Staging(deadline)) => {
                if Instant::now() >= deadline || self.entries > 100_000 {
                    return Err(invalid("staging traversal exceeds time or entry limit"));
                }
            }
            Some(TimedWalk::Uninstall { start, recorded }) => {
                // A receipt describes output files, not its directories or build
                // scratch. Grant time for the larger of recorded and visited counts.
                let count = recorded.max(self.entries).min(MAX_ENTRIES);
                let allowance = 5_000 + (count as u64).div_ceil(4);
                Self::limit(
                    "elapsed milliseconds",
                    start.elapsed().as_millis() as u64,
                    allowance,
                )?;
            }
            None => {}
        };
        Self::limit("entries", self.entries as u64, MAX_ENTRIES as u64)?;
        Self::limit("depth", depth as u64, MAX_DEPTH as u64)?;
        self.metadata(name_bytes)?;
        Ok(())
    }

    fn same_filesystem(&self, device: libc::dev_t) -> io::Result<()> {
        if self.device.is_some_and(|root| root != device) {
            return Err(io::Error::new(io::ErrorKind::InvalidData, MountBoundary));
        }
        Ok(())
    }

    fn metadata(&mut self, bytes: usize) -> io::Result<()> {
        self.metadata = self.metadata.saturating_add(bytes);
        Self::limit(
            "metadata bytes",
            self.metadata as u64,
            MAX_METADATA_BYTES as u64,
        )
    }

    fn bytes(&mut self, bytes: u64) -> io::Result<()> {
        self.bytes = self.bytes.saturating_add(bytes);
        Self::limit("apparent bytes", self.bytes, MAX_FILE_BYTES)
    }

    fn check(&self) -> io::Result<()> {
        if let Some(check) = self.control {
            check()?;
        }
        Ok(())
    }
}

/// Owns fdopendir's descriptor and always closes the directory stream.
struct Stream(*mut libc::DIR);

impl Drop for Stream {
    fn drop(&mut self) {
        // SAFETY: self owns a successful fdopendir result.
        unsafe { libc::closedir(self.0) };
    }
}

fn visit(directory: &File, mut visitor: impl FnMut(&CStr) -> io::Result<()>) -> io::Result<()> {
    // A fresh open description avoids sharing directory offsets across scans.
    let scan = open_dir(directory, c".")?;
    use std::os::fd::IntoRawFd;
    let fd = scan.into_raw_fd();
    // SAFETY: fd is an owned directory descriptor transferred on success.
    let stream = unsafe { libc::fdopendir(fd) };
    if stream.is_null() {
        let error = io::Error::last_os_error();
        // SAFETY: fdopendir failed, so ownership did not transfer.
        drop(unsafe { File::from_raw_fd(fd) });
        return Err(error);
    }
    let stream = Stream(stream);
    loop {
        // SAFETY: errno is thread-local; clear it to distinguish EOF from error.
        unsafe { *errno_location() = 0 };
        // SAFETY: stream remains live; entry is consumed before the next call.
        let entry = unsafe { libc::readdir(stream.0) };
        if entry.is_null() {
            let error = io::Error::last_os_error();
            return if error.raw_os_error() == Some(0) {
                Ok(())
            } else {
                Err(error)
            };
        }
        // SAFETY: readdir supplies a terminated d_name valid until next call.
        let name = unsafe { CStr::from_ptr((*entry).d_name.as_ptr()) };
        if name.to_bytes() != b"." && name.to_bytes() != b".." {
            visitor(name)?;
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "android"))]
unsafe fn errno_location() -> *mut libc::c_int {
    // SAFETY: libc returns the calling thread's errno storage.
    unsafe { libc::__errno_location() }
}

#[cfg(any(target_os = "macos", target_os = "ios", target_os = "freebsd"))]
unsafe fn errno_location() -> *mut libc::c_int {
    // SAFETY: libc returns the calling thread's errno storage.
    unsafe { libc::__error() }
}

fn unlink(parent: &File, name: &CStr, directory: bool) -> io::Result<()> {
    let flags = if directory { libc::AT_REMOVEDIR } else { 0 };
    // SAFETY: parent/name are live; unlinkat never follows the final symlink.
    if unsafe { libc::unlinkat(parent.as_raw_fd(), name.as_ptr(), flags) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn remove_at(parent: &File, name: &CStr, depth: usize, budget: &mut Budget<'_>) -> io::Result<()> {
    if depth != 0 {
        budget.entry(name.to_bytes().len(), depth)?;
    }
    let before = stat_at(parent, name)?;
    budget.same_filesystem(before.st_dev)?;
    match kind(&before) {
        libc::S_IFDIR => {
            let directory = open_dir(parent, name)?;
            let opened = stat_file(&directory)?;
            if !same_inode(&before, &opened) {
                return Err(invalid("receipt directory changed while opening"));
            }
            remove_directory(parent, name, &directory, &opened, depth, budget)
        }
        // unlinkat removes only this inode; opening a FIFO/device would be
        // unsafe, but deleting its receipt-relative directory entry is not.
        _ => unlink(parent, name, false),
    }
}

fn remove_directory(
    parent: &File,
    name: &CStr,
    directory: &File,
    id: &libc::stat,
    depth: usize,
    budget: &mut Budget<'_>,
) -> io::Result<()> {
    loop {
        if !same_inode(id, &stat_at(parent, name)?) {
            return Err(invalid("receipt directory changed while removing"));
        }
        visit(directory, |child| {
            remove_at(directory, child, depth + 1, budget)
        })?;
        if !same_inode(id, &stat_at(parent, name)?) {
            return Err(invalid("receipt directory changed while removing"));
        }
        match unlink(parent, name, true) {
            // Catch files created since readdir. All passes share the same
            // budget, including retries when competing writers remove files.
            Err(error)
                if budget.device.is_some() && error.kind() == io::ErrorKind::DirectoryNotEmpty =>
            {
                budget.entry(name.to_bytes().len(), depth)?
            }
            result => return result,
        }
    }
}

// ADR 0044 §4: charge allocated blocks as well as apparent bytes, including
// directory blocks; small files must not evade the disk ceiling.
fn allocated_size(stat: &libc::stat) -> io::Result<u64> {
    let blocks = u64::try_from(stat.st_blocks).map_err(|_| invalid("negative block count"))?;
    Ok(size(stat)?.max(blocks.saturating_mul(512)))
}

fn usage(directory: &File, depth: usize, budget: &mut Budget<'_>) -> io::Result<u64> {
    let mut total = 0u64;
    visit(directory, |name| {
        budget.entry(name.to_bytes().len(), depth + 1)?;
        let stat = match stat_at(directory, name) {
            Ok(stat) => stat,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error),
        };
        let bytes = match kind(&stat) {
            libc::S_IFDIR => match open_dir(directory, name) {
                Ok(child) => {
                    allocated_size(&stat)?.saturating_add(usage(&child, depth + 1, budget)?)
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => 0,
                Err(error) => return Err(error),
            },
            libc::S_IFREG | libc::S_IFLNK => {
                let bytes = allocated_size(&stat)?;
                budget.bytes(bytes)?;
                bytes
            }
            _ => 0, // Transient build FIFOs/sockets have no file payload.
        };
        total = total
            .checked_add(bytes)
            .ok_or_else(|| invalid("receipt size overflow"))?;
        Ok(())
    })?;
    Ok(total)
}

fn manifest(
    directory: &File,
    prefix: &str,
    depth: usize,
    budget: &mut Budget<'_>,
    entries: &mut Vec<Entry>,
    ignore_git: bool,
    hash_files: bool,
) -> io::Result<()> {
    visit(directory, |name| {
        if ignore_git && name.to_bytes() == b".git" {
            return Ok(());
        }
        let text = OsStr::from_bytes(name.to_bytes())
            .to_str()
            .ok_or_else(|| invalid("receipt entry path is not UTF-8"))?;
        let path = if prefix.is_empty() {
            text.to_owned()
        } else {
            format!("{prefix}/{text}")
        };
        budget.entry(path.len(), depth + 1)?;
        let before = stat_at(directory, name)?;
        budget.same_filesystem(before.st_dev)?;
        match kind(&before) {
            libc::S_IFDIR => {
                let child = open_dir(directory, name)?;
                let opened = stat_file(&child)?;
                if before.st_dev != opened.st_dev || before.st_ino != opened.st_ino {
                    return Err(invalid("receipt directory changed while opening"));
                }
                manifest(
                    &child,
                    &path,
                    depth + 1,
                    budget,
                    entries,
                    ignore_git,
                    hash_files,
                )?;
                if matches!(budget.timed, Some(TimedWalk::Uninstall { .. })) {
                    // A trailing slash distinguishes even an empty directory
                    // from a zero-byte regular file in deletion consent.
                    let mut path = path;
                    path.push('/');
                    entries.push(Entry {
                        path,
                        bytes: 0,
                        sha256: None,
                        symlink: None,
                    });
                }
            }
            libc::S_IFREG => {
                let bytes = size(&before)?;
                budget.bytes(bytes)?;
                let sha256 = if hash_files {
                    Some(hash_file(directory, name, &before, &|| budget.check())?)
                } else {
                    None
                };
                entries.push(Entry {
                    path,
                    bytes,
                    sha256,
                    symlink: None,
                });
            }
            libc::S_IFLNK => {
                let expected = size(&before)?;
                Budget::limit("symlink target bytes", expected, MAX_LINK_BYTES as u64)?;
                let mut target = vec![0_u8; expected as usize + 1];
                // SAFETY: parent/name are live and target is writable storage.
                let length = unsafe {
                    libc::readlinkat(
                        directory.as_raw_fd(),
                        name.as_ptr(),
                        target.as_mut_ptr().cast(),
                        target.len(),
                    )
                };
                if length < 0 {
                    return Err(io::Error::last_os_error());
                }
                let length = length as usize;
                if length != expected as usize {
                    return Err(invalid("receipt symlink changed while reading"));
                }
                target.truncate(length);
                budget.metadata(length)?;
                budget.bytes(length as u64)?;
                if !unchanged(&before, &stat_at(directory, name)?) {
                    return Err(invalid("receipt symlink changed while reading"));
                }
                entries.push(Entry {
                    path,
                    bytes: length as u64,
                    sha256: None,
                    symlink: Some(
                        String::from_utf8(target)
                            .map_err(|_| invalid("receipt symlink target is not UTF-8"))?,
                    ),
                });
            }
            _ => return Err(invalid("receipt tree contains a special file")),
        }
        Ok(())
    })
}

// Keep the hashing buffer out of recursive traversal stack frames.
fn hash_file(
    directory: &File,
    name: &CStr,
    before: &libc::stat,
    check: &dyn Fn() -> io::Result<()>,
) -> io::Result<String> {
    let mut file = open_regular(directory, name)?;
    if !unchanged(before, &stat_file(&file)?) {
        return Err(invalid("receipt file changed while opening"));
    }
    let bytes = size(before)?;
    let mut hasher = Sha256::new();
    let mut buffer = [0_u8; 64 * 1024];
    let mut observed = 0_u64;
    loop {
        check()?;
        let count = match file.read(&mut buffer) {
            Ok(count) => count,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        if count == 0 {
            break;
        }
        observed = observed.saturating_add(count as u64);
        if observed > bytes {
            return Err(invalid("receipt file grew while hashing"));
        }
        hasher.update(&buffer[..count]);
    }
    if observed != bytes || !unchanged(before, &stat_file(&file)?) {
        return Err(invalid("receipt file changed while hashing"));
    }
    Ok(hex::encode(hasher.finalize()))
}

#[cfg(test)]
mod tests {
    #[test] // T57: consent is checked before unlink, not an exact unlink quota.
    fn uninstall_removes_an_entry_created_after_the_inventory() {
        let home = tempfile::tempdir().unwrap();
        let parent = Directory::create(&home.path().join("installs")).unwrap();
        parent.create_dir(Path::new("job")).unwrap();
        let job = parent.open_directory(Path::new("job")).unwrap();
        job.write(Path::new("original"), b"data").unwrap();
        assert_eq!(job.metadata_entries(0).unwrap().len(), 1);
        job.write(Path::new("late"), b"new").unwrap();
        parent.remove_installation(Path::new("job"), &job).unwrap();
        assert!(parent.absent(Path::new("job")).unwrap());
    }

    #[test] // T57: a foreign device is never eligible for descent.
    fn uninstall_refuses_a_foreign_device() {
        let budget = Budget {
            device: Some(7),
            ..Budget::default()
        };
        budget.same_filesystem(7).unwrap();
        assert!(budget
            .same_filesystem(8)
            .unwrap_err()
            .get_ref()
            .unwrap()
            .is::<MountBoundary>());
    }

    #[cfg(target_os = "linux")]
    #[test] // T57: place a real tmpfs in a private, unprivileged mount namespace.
    fn uninstall_inventory_refuses_a_mounted_subtree() {
        const CHILD: &str = "KEYSTONE_T57_MOUNTED_RECEIPT";
        if let Some(path) = std::env::var_os(CHILD) {
            let dir = Directory::open(Path::new(&path)).unwrap();
            let error = dir.metadata_entries(0).unwrap_err();
            assert!(error.get_ref().unwrap().is::<MountBoundary>(), "{error}");
            assert_eq!(dir.read(Path::new("keep"), 16).unwrap(), b"untouched");
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("receipt");
        let dir = Directory::create(&path).unwrap();
        dir.create_dir(Path::new("mounted")).unwrap();
        dir.write(Path::new("keep"), b"untouched").unwrap();
        let result = std::process::Command::new("bwrap")
            .args([
                "--unshare-user",
                "--unshare-pid",
                "--ro-bind",
                "/",
                "/",
                "--proc",
                "/proc",
                "--dev",
                "/dev",
                "--tmpfs",
            ])
            .arg(path.join("mounted"))
            .arg("--")
            .arg(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "engine_install::safe_fs::tests::uninstall_inventory_refuses_a_mounted_subtree",
            ])
            .env(CHILD, &path)
            .output();
        let output = match result {
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                eprintln!("skip live mount: bwrap unavailable");
                return;
            }
            result => result.unwrap(),
        };
        let stderr = String::from_utf8_lossy(&output.stderr);
        if !output.status.success()
            && stderr.starts_with("bwrap:")
            && (stderr.contains("namespace") || stderr.contains("Operation not permitted"))
        {
            eprintln!("skip live mount: unprivileged namespaces unavailable");
            return;
        }
        assert!(
            output.status.success(),
            "{}\n{stderr}",
            String::from_utf8_lossy(&output.stdout)
        );
        assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
    }

    use super::*;
    use std::fs;
    use std::os::unix::fs::{symlink, MetadataExt};

    // T57: cleanup unlinks planted symlinks, preserving outside data.
    #[test]
    fn t57_cleanup_never_follows_planted_symlinks() {
        let temporary = tempfile::tempdir().unwrap();
        let outside = temporary.path().join("outside");
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("canary"), b"untouched").unwrap();
        let path = temporary.path().join("receipt");
        let directory = Directory::create(&path).unwrap();
        directory.create_dir(Path::new("partial/nested")).unwrap();
        directory
            .write(Path::new("partial/nested/output"), b"partial")
            .unwrap();
        symlink(&outside, path.join("partial/escape")).unwrap();
        symlink(outside.join("canary"), path.join("partial/canary")).unwrap();
        directory.remove(Path::new("partial")).unwrap();
        assert!(!path.join("partial").exists());
        assert_eq!(fs::read(outside.join("canary")).unwrap(), b"untouched");
    }

    // T57: all relative operations reject lexical escapes and symlink ancestors.
    #[test]
    fn t57_unsafe_paths_and_unprotected_roots_are_refused() {
        let temporary = tempfile::tempdir().unwrap();
        let path = temporary.path().join("receipt");
        let directory = Directory::create(&path).unwrap();
        for path in ["", ".", "..", "a/../b", "a/./b", "/absolute", "a//b", "a/"] {
            let path = Path::new(path);
            assert!(directory.create_dir(path).is_err());
            assert!(directory.write(path, b"no").is_err());
            assert!(directory.read(path, 10).is_err());
            assert!(directory.remove(path).is_err());
        }
        let outside = temporary.path().join("outside");
        fs::create_dir(&outside).unwrap();
        symlink(&outside, path.join("escape")).unwrap();
        assert!(directory.create_dir(Path::new("escape/nested")).is_err());
        assert!(directory.write(Path::new("escape/output"), b"no").is_err());
        assert!(Directory::create(&path.join("escape/new")).is_err());
        assert!(Directory::open(&path.join("escape")).is_err());
        assert!(!outside.join("output").exists());
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(Directory::open(&path).is_err());
    }

    // T57: atomic replacement leaves open readers on the old inode, not partial bytes.
    #[test]
    fn t57_atomic_private_files_and_bounded_reads() {
        let temporary = tempfile::tempdir().unwrap();
        let path = temporary.path().join("receipt");
        let directory = Directory::create(&path).unwrap();
        assert_eq!(fs::metadata(&path).unwrap().mode() & 0o777, 0o700);
        directory.write(Path::new("receipt.json"), b"old").unwrap();
        let mut old = File::open(path.join("receipt.json")).unwrap();
        directory
            .write(Path::new("receipt.json"), b"complete new receipt")
            .unwrap();
        let mut old_bytes = Vec::new();
        old.read_to_end(&mut old_bytes).unwrap();
        assert_eq!(old_bytes, b"old");
        assert_eq!(
            directory.read(Path::new("receipt.json"), 20).unwrap(),
            b"complete new receipt"
        );
        assert!(directory.read(Path::new("receipt.json"), 3).is_err());
        assert_eq!(
            fs::metadata(path.join("receipt.json")).unwrap().mode() & 0o777,
            0o600
        );
        symlink("receipt.json", path.join("link")).unwrap();
        assert!(directory.write(Path::new("link"), b"no").is_err());
        assert!(directory.read(Path::new("link"), 20).is_err());
        assert_eq!(fs::read_dir(&path).unwrap().count(), 2);
    }

    // T57: regular files are hashed; system-Python venv links retain only text.
    #[test]
    fn t57_manifest_streams_hashes_without_following_links() {
        let temporary = tempfile::tempdir().unwrap();
        let path = temporary.path().join("receipt");
        let directory = Directory::create(&path).unwrap();
        directory.create_dir(Path::new("venv/bin")).unwrap();
        directory.write(Path::new("venv/payload"), b"abc").unwrap();
        symlink("/usr/bin/python3", path.join("venv/bin/python")).unwrap();
        let entries = directory
            .entries_under(Path::new("venv"), false, true)
            .unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(
            entries[0],
            Entry {
                path: "venv/bin/python".into(),
                bytes: 16,
                sha256: None,
                symlink: Some("/usr/bin/python3".into()),
            }
        );
        assert_eq!(
            entries[1],
            Entry {
                path: "venv/payload".into(),
                bytes: 3,
                sha256: Some(
                    "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad".into()
                ),
                symlink: None,
            }
        );
        assert_eq!(
            directory
                .entries_under(Path::new("venv"), false, true)
                .unwrap(),
            entries
        );
        assert!(serde_json::to_string(&entries)
            .unwrap()
            .contains("/usr/bin/python3"));
    }

    // T57: bounded streamed writes publish only complete files; provider output
    // uses exclusive mode-0600 files and refuses planted links.
    #[test]
    fn t57_streamed_and_exclusive_file_operations() {
        let temporary = tempfile::tempdir().unwrap();
        let path = temporary.path().join("receipt");
        let directory = Directory::create(&path).unwrap();
        directory.write(Path::new("artifact"), b"old").unwrap();
        assert!(directory
            .write_stream(Path::new("artifact"), &b"oversized"[..], 3)
            .is_err());
        assert_eq!(directory.read(Path::new("artifact"), 3).unwrap(), b"old");
        assert_eq!(
            directory
                .write_stream(Path::new("artifact"), &b"new bytes"[..], 9)
                .unwrap(),
            9
        );
        let mut file = directory.open_file(Path::new("artifact")).unwrap();
        let mut bytes = String::new();
        file.read_to_string(&mut bytes).unwrap();
        assert_eq!(bytes, "new bytes");
        let mut provider = directory.create_new_file(Path::new("download")).unwrap();
        provider.write_all(b"download").unwrap();
        provider.sync_all().unwrap();
        assert!(directory.create_new_file(Path::new("download")).is_err());
        assert_eq!(
            fs::metadata(path.join("download")).unwrap().mode() & 0o777,
            0o600
        );
        symlink("artifact", path.join("link")).unwrap();
        assert!(directory.create_new_file(Path::new("link")).is_err());
        assert!(directory.open_file(Path::new("link")).is_err());
        assert!(directory.open_file_write(Path::new("link")).is_err());
        assert!(directory.open_file_write(Path::new("artifact")).is_ok());
        let entries = directory.metadata_entries(0).unwrap();
        assert_eq!(
            entries
                .iter()
                .find(|entry| entry.path == "artifact")
                .unwrap()
                .bytes,
            9
        );
        assert_eq!(
            entries
                .iter()
                .find(|entry| entry.path == "link")
                .unwrap()
                .symlink
                .as_deref(),
            Some("artifact")
        );
        assert_eq!(fs::read_dir(path).unwrap().count(), 3);
    }

    // T57: hostile special files and excessive tree depth fail explicitly.
    #[test]
    fn t57_special_files_and_excessive_depth_are_refused() {
        let temporary = tempfile::tempdir().unwrap();
        let path = temporary.path().join("receipt");
        let directory = Directory::create(&path).unwrap();
        let fifo = CString::new(path.join("fifo").as_os_str().as_bytes()).unwrap();
        // SAFETY: fifo is terminated and belongs to this disposable fixture.
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
        assert!(directory.metadata_entries(0).is_err());
        assert!(directory.read(Path::new("fifo"), 10).is_err());
        directory.remove(Path::new("fifo")).unwrap();
        let mut nested = path;
        for _ in 0..=MAX_DEPTH {
            nested.push("d");
            fs::create_dir(&nested).unwrap();
        }
        assert_eq!(
            directory.metadata_entries(0).unwrap_err().to_string(),
            "depth: observed 65, limit 64"
        );
        assert!(directory.remove(Path::new("d")).is_err());
    }

    // T57: entry, metadata and aggregate-byte caps fail without huge fixtures.
    #[test]
    fn t57_traversal_budgets_are_explicit_errors() {
        let mut entries = Budget {
            entries: MAX_ENTRIES,
            ..Budget::default()
        };
        assert!(entries.entry(1, 1).is_err());
        let mut metadata = Budget::default();
        assert!(metadata.metadata(MAX_METADATA_BYTES + 1).is_err());
        let mut bytes = Budget::default();
        assert!(bytes.bytes(MAX_FILE_BYTES + 1).is_err());
    }

    #[test] // T58
    fn uninstall_inventory_does_not_hash_and_deadline_is_explicit() {
        let temporary = tempfile::tempdir().unwrap();
        let directory = Directory::create(&temporary.path().join("receipt")).unwrap();
        let sparse = directory.create_new_file(Path::new("large")).unwrap();
        sparse.set_len(8 << 30).unwrap();
        let entries = directory.metadata_entries(0).unwrap();
        assert_eq!(entries[0].bytes, 8 << 30);
        assert_eq!(entries[0].sha256, None);
        let mut budget = Budget::inventory(100_000);
        let Some(TimedWalk::Uninstall { start, .. }) = &mut budget.timed else {
            unreachable!()
        };
        *start -= Duration::from_secs(6);
        budget.entry(1, 1).unwrap();
        let Some(TimedWalk::Uninstall { start, .. }) = &mut budget.timed else {
            unreachable!()
        };
        *start -= Duration::from_secs(25);
        let error = budget.entry(1, 1).unwrap_err().to_string();
        assert!(error.contains("elapsed milliseconds: observed"));
        assert!(error.contains("limit 30000"));
    }

    #[test] // T57: each file-hash chunk and traversal step cooperatively polls.
    fn controlled_manifest_hashing_stops_inside_a_file() {
        let home = tempfile::tempdir().unwrap();
        let dir = Directory::create(&home.path().join("job")).unwrap();
        dir.create_dir(Path::new("venv")).unwrap();
        dir.write(Path::new("venv/payload"), &vec![b'x'; 128 * 1024 + 1])
            .unwrap();
        for reason in ["cancelled", "timeout"] {
            let checks = std::cell::Cell::new(0);
            let error = dir
                .entries_under_controlled(Path::new("venv"), false, true, &|| {
                    checks.set(checks.get() + 1);
                    if checks.get() == 4 {
                        Err(io::Error::other(reason))
                    } else {
                        Ok(())
                    }
                })
                .unwrap_err();
            assert_eq!(error.to_string(), reason);
            assert_eq!(checks.get(), 4);
        }
        assert!(dir.entries_under(Path::new("venv"), false, true).is_ok());
    }

    #[test] // T57: durable cancellation and real deadline use the same control in blocking work.
    fn blocking_control_observes_marker_flag_and_deadline() {
        let home = tempfile::tempdir().unwrap();
        let dir = Directory::create(&home.path().join("job")).unwrap();
        let cancel = Arc::new(AtomicBool::new(false));
        let control = Control::new(
            &dir,
            cancel.clone(),
            Instant::now() + Duration::from_secs(5),
            None,
        )
        .unwrap();
        control.check().unwrap();
        cancel.store(true, Ordering::Release);
        assert_eq!(control.check().unwrap_err().to_string(), "cancelled");
        cancel.store(false, Ordering::Release);
        dir.write(Path::new("cancel.request"), b"cancel").unwrap();
        assert_eq!(control.check().unwrap_err().to_string(), "cancelled");
        dir.remove(Path::new("cancel.request")).unwrap();
        let expired =
            Control::new(&dir, cancel, Instant::now() - Duration::from_secs(1), None).unwrap();
        assert_eq!(expired.check().unwrap_err().to_string(), "timeout");
    }
}
