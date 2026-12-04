//! Issue #360: immutable SQLite inspection reads only the main database through
//! a no-follow, read-only boundary, reporting any permitted atime-only fallback.
use std::ffi::{c_char, c_int, c_void, CStr, CString};
#[cfg(test)]
use std::fs;
use std::fs::{File, Metadata};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::atomic::{AtomicU64, Ordering};

use capyctl_store::{migrations, StoreError};
use nix::fcntl::{self, OFlag, OpenHow, ResolveFlag};
use nix::sys::stat::Mode;
use nix::unistd::geteuid;
use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
use rusqlite::{ffi, Connection, OpenFlags};

pub(super) struct Failure {
    pub code: &'static str,
    pub detail: String,
    pub exit: u8,
    pub atime_preserved: bool,
    pub store_error: Option<StoreError>,
}

impl Failure {
    pub fn io(error: io::Error) -> Self {
        let detail = error.to_string();
        let (code, exit) = match error.kind() {
            io::ErrorKind::PermissionDenied if detail.starts_with("unsafe controller ") => {
                ("invalid_config", 2)
            }
            io::ErrorKind::PermissionDenied | io::ErrorKind::Unsupported => {
                ("inspection_unavailable", 28)
            }
            io::ErrorKind::NotFound | io::ErrorKind::WouldBlock => ("inspection_changed", 6),
            io::ErrorKind::NotADirectory | io::ErrorKind::InvalidInput => ("invalid_config", 2),
            _ if error.raw_os_error() == Some(libc::ELOOP) => ("inspection_changed", 6),
            _ => ("internal", 13),
        };
        Self {
            code,
            detail,
            exit,
            atime_preserved: true,
            store_error: None,
        }
    }

    fn store(path: &Path, error: StoreError) -> Self {
        let primary = match &error {
            StoreError::Sql(rusqlite::Error::SqliteFailure(code, _)) => {
                Some(code.extended_code & 0xff)
            }
            _ => None,
        };
        let retry = matches!(primary, Some(ffi::SQLITE_BUSY | ffi::SQLITE_LOCKED));
        let limited = primary == Some(ffi::SQLITE_AUTH);
        Self {
            code: if retry {
                "inspection_changed"
            } else if limited {
                "inspection_unavailable"
            } else {
                "internal"
            },
            detail: format!("cannot inspect {}: {error}", path.display()),
            exit: if retry {
                6
            } else if limited {
                28
            } else {
                13
            },
            atime_preserved: true,
            store_error: if retry || limited { None } else { Some(error) },
        }
    }
}

// Issue #360: O_NOATIME is a guarantee only when the local kernel owns access
// metadata. Network servers can maintain atime independently (notably NFS);
// stacked/FUSE/unknown implementations are not assumed to propagate the flag.
pub(super) fn noatime_filesystem_supported(magic: u64) -> bool {
    matches!(
        magic & 0xffff_ffff,
        0x0000_ef53 // ext2/3/4
        | 0x5846_5342 // XFS
        | 0x9123_683e // Btrfs
        | 0x0102_1994 // tmpfs
        | 0x8584_58f6 // ramfs
        | 0xf2f5_2010 // F2FS
    )
}

/// Resolve components from retained directory descriptors without following
/// links or reading directories. Rejected intermediates never resolve a suffix.
pub(super) fn metadata(path: &Path) -> io::Result<Metadata> {
    use std::path::Component;
    let anchor = if path.is_absolute() {
        Path::new("/")
    } else {
        Path::new(".")
    };
    let fd = fcntl::open(
        anchor,
        OFlag::O_PATH | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC,
        Mode::empty(),
    )
    .map_err(|error| path_error(path, error.into()))?;
    // SAFETY: nix returned a fresh descriptor; this File takes sole ownership.
    let mut directory = unsafe { File::from_raw_fd(fd) };
    let mut components = path
        .components()
        .enumerate()
        .filter(|(_, part)| !matches!(part, Component::RootDir | Component::CurDir))
        .peekable();
    while let Some((index, component)) = components.next() {
        let fd = fcntl::openat(
            Some(directory.as_raw_fd()),
            Path::new(component.as_os_str()),
            OFlag::O_PATH | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
            Mode::empty(),
        )
        .map_err(|error| path_error(path, error.into()))?;
        // SAFETY: nix returned a fresh descriptor, independent of directory.
        let next = unsafe { File::from_raw_fd(fd) };
        let metadata = next.metadata().map_err(|error| path_error(path, error))?;
        if components.peek().is_none() {
            return Ok(metadata);
        }
        if metadata.file_type().is_symlink() {
            let offending: PathBuf = path.components().take(index + 1).collect();
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!(
                    "unsafe controller state path {}: it is a symbolic link; name its real path",
                    offending.display()
                ),
            ));
        }
        if !metadata.is_dir() {
            return Err(path_error(
                path,
                io::Error::from_raw_os_error(libc::ENOTDIR),
            ));
        }
        directory = next;
    }
    directory
        .metadata()
        .map_err(|error| path_error(path, error))
}

fn path_error(path: &Path, error: io::Error) -> io::Error {
    io::Error::new(error.kind(), format!("{}: {error}", path.display()))
}

fn open_nofollow(path: &Path, flags: OFlag) -> io::Result<File> {
    open_nofollow_at(libc::AT_FDCWD, path, flags, false)
}

fn open_nofollow_at(
    directory: c_int,
    path: &Path,
    flags: OFlag,
    same_mount: bool,
) -> io::Result<File> {
    let resolve = ResolveFlag::RESOLVE_NO_SYMLINKS
        | ResolveFlag::RESOLVE_NO_MAGICLINKS
        | if same_mount {
            ResolveFlag::RESOLVE_BENEATH | ResolveFlag::RESOLVE_NO_XDEV
        } else {
            ResolveFlag::empty()
        };
    let how = OpenHow::new().flags(flags).resolve(resolve);
    let descriptor = fcntl::openat2(directory, path, how).map_err(|error| {
        match error {
            nix::errno::Errno::ENOSYS | nix::errno::Errno::EINVAL | nix::errno::Errno::EOPNOTSUPP => {
                io::Error::new(io::ErrorKind::Unsupported,
                    "the kernel/filesystem cannot provide openat2 strict no-follow access; no fallback was attempted")
            }
            nix::errno::Errno::ELOOP if !same_mount => {
                io::Error::new(io::ErrorKind::WouldBlock, "a symbolic link prevents strict no-follow access")
            }
            _ => error.into(),
        }
    })?;
    // SAFETY: nix returned a fresh descriptor with caller-fixed, non-creating flags.
    Ok(unsafe { File::from_raw_fd(descriptor) })
}

/// Metadata-only descriptor: no file data access and no advisory lock.
pub(super) fn path_file(path: &Path) -> io::Result<File> {
    open_nofollow(path, OFlag::O_PATH | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC).map_err(|error| {
        if error.raw_os_error() == Some(libc::EPERM) {
            path_error(
                path,
                io::Error::new(
                    io::ErrorKind::Unsupported,
                    "the kernel refused the metadata-only no-follow boundary",
                ),
            )
        } else {
            path_error(path, error)
        }
    })
}

pub(super) fn filesystem_magic(file: &File) -> io::Result<u64> {
    nix::sys::statfs::fstatfs(file)
        .map(|filesystem| filesystem.filesystem_type().0 as u64)
        .map_err(Into::into)
}

/// Ask the kernel whether mkdir could use the nearest existing ancestor.
/// This uses no data access, follows no links and never attempts a write.
pub(super) fn directory_creation_access(path: &Path) -> io::Result<()> {
    let directory = path_file(path)?;
    nix::unistd::faccessat(
        Some(directory.as_raw_fd()),
        c"",
        nix::unistd::AccessFlags::W_OK | nix::unistd::AccessFlags::X_OK,
        nix::fcntl::AtFlags::AT_EACCESS | nix::fcntl::AtFlags::AT_EMPTY_PATH,
    )
    .map_err(|error| {
        let error = match error {
            nix::errno::Errno::ENOSYS
            | nix::errno::Errno::EINVAL
            | nix::errno::Errno::EOPNOTSUPP
            | nix::errno::Errno::EPERM => io::Error::new(
                io::ErrorKind::Unsupported,
                "the kernel cannot provide retained-descriptor creation-access inspection",
            ),
            error => error.into(),
        };
        path_error(path, error)
    })
}

/// Read kernel evidence only from this procfs mount, never a masked file.
pub(super) fn proc_file(path: &Path) -> io::Result<File> {
    let root = path_file(Path::new("/proc"))?;
    if filesystem_magic(&root)? & 0xffff_ffff != 0x9fa0 {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "kernel evidence is not on a verified procfs mount",
        ));
    }
    let file = open_nofollow_at(
        root.as_raw_fd(),
        path,
        OFlag::O_RDONLY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC | OFlag::O_NONBLOCK,
        true,
    )
    .map_err(|error| {
        if matches!(error.raw_os_error(), Some(libc::EXDEV | libc::ELOOP)) {
            io::Error::new(
                io::ErrorKind::Unsupported,
                format!(
                    "kernel evidence {} crosses a mount or symbolic link",
                    path.display()
                ),
            )
        } else {
            path_error(path, error)
        }
    })?;
    if filesystem_magic(&file)? & 0xffff_ffff != 0x9fa0 || !file.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            format!(
                "kernel evidence {} is not a regular procfs file",
                path.display()
            ),
        ));
    }
    Ok(file)
}

pub(super) struct ReadOnlyFile {
    pub file: File,
    pub atime_preserved: bool,
}

fn noatime_denied_by_ownership(error: &io::Error, owner: u32) -> bool {
    error.raw_os_error() == Some(libc::EPERM) && owner != geteuid().as_raw()
}

pub(super) fn open_readonly(path: &Path) -> io::Result<ReadOnlyFile> {
    // Inspect the filesystem through O_PATH before requesting any data access.
    // Unsupported filesystems and unavailable openat2 never get a plain-RO retry.
    let probe = path_file(path)?;
    let before = probe.metadata().map_err(|error| path_error(path, error))?;
    if before.file_type().is_symlink() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("inspection refuses symbolic link {}", path.display()),
        ));
    }
    if !before.is_file() {
        return Err(io::Error::other(format!(
            "{} is not a regular inspection file",
            path.display()
        )));
    }
    if before.nlink() != 1 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "inspection requires a single-link regular file at {}",
                path.display()
            ),
        ));
    }
    let magic = filesystem_magic(&probe).map_err(|error| path_error(path, error))?;
    if !noatime_filesystem_supported(magic) {
        return Err(io::Error::new(io::ErrorKind::Unsupported, format!(
            "{}: strict no-atime access is not guaranteed on filesystem type 0x{magic:x}; no data was opened and no fallback was attempted", path.display()
        )));
    }
    let flags = OFlag::O_RDONLY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC | OFlag::O_NONBLOCK;
    let (file, atime_preserved) = match open_nofollow(path, flags | OFlag::O_NOATIME) {
        Ok(file) => (file, true),
        Err(error) if noatime_denied_by_ownership(&error, before.uid()) => {
            // Linux refuses O_NOATIME without ownership or CAP_FOWNER. The
            // explicitly reported fallback grants no write/create capability.
            (
                open_nofollow(path, flags).map_err(|error| path_error(path, error))?,
                false,
            )
        }
        Err(error) => return Err(path_error(path, error)),
    };
    let after = file.metadata().map_err(|error| path_error(path, error))?;
    if !same(&before, &after) {
        return Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            format!("inspection file {} changed while opening", path.display()),
        ));
    }
    Ok(ReadOnlyFile {
        file,
        atime_preserved,
    })
}

pub(super) fn same(a: &Metadata, b: &Metadata) -> bool {
    a.dev() == b.dev()
        && a.ino() == b.ino()
        && a.mode() == b.mode()
        && a.uid() == b.uid()
        && a.gid() == b.gid()
        && a.nlink() == b.nlink()
        && a.len() == b.len()
        && a.mtime() == b.mtime()
        && a.mtime_nsec() == b.mtime_nsec()
        // A reported plain-RO fallback may change atime, but not identity,
        // contents, permissions, ownership or the change timestamp.
        && a.ctime() == b.ctime()
        && a.ctime_nsec() == b.ctime_nsec()
}

struct Context {
    main: PathBuf,
    expected: Metadata,
    error: Option<io::Error>,
    atime_preserved: bool,
}

#[repr(C)]
struct ReadFile {
    base: ffi::sqlite3_file,
    file: File,
    context: *mut Context,
}

// SQLite supplies aligned szOsFile bytes and serializes calls on this connection.
// Each callback only dereferences memory owned until xClose. No Rust references
// or database handles cross a thread or survive the registered VFS guard.
unsafe fn handle<'a>(file: *mut ffi::sqlite3_file) -> &'a mut ReadFile {
    &mut *file.cast::<ReadFile>()
}

unsafe extern "C" fn open(
    vfs: *mut ffi::sqlite3_vfs,
    name: *const c_char,
    out: *mut ffi::sqlite3_file,
    flags: c_int,
    out_flags: *mut c_int,
) -> c_int {
    (*out).pMethods = ptr::null();
    let context = &mut *((*vfs).pAppData.cast::<Context>());
    // Immutable inspection has no reason to open a sidecar or temporary file.
    // Refuse unexpected capabilities instead of silently downgrading them.
    let allowed = ffi::SQLITE_OPEN_READONLY
        | ffi::SQLITE_OPEN_MAIN_DB
        | ffi::SQLITE_OPEN_URI
        | ffi::SQLITE_OPEN_PRIVATECACHE
        | ffi::SQLITE_OPEN_NOFOLLOW;
    if name.is_null()
        || flags & !allowed != 0
        || flags & ffi::SQLITE_OPEN_READONLY == 0
        || flags & ffi::SQLITE_OPEN_MAIN_DB == 0
    {
        return ffi::SQLITE_READONLY;
    }
    let path = Path::new(std::ffi::OsStr::from_bytes(CStr::from_ptr(name).to_bytes()));
    if path != context.main {
        return ffi::SQLITE_CANTOPEN;
    }
    match open_readonly(path) {
        Ok(opened) => {
            context.atime_preserved &= opened.atime_preserved;
            let file = opened.file;
            match file.metadata() {
                Ok(opened) if same(&context.expected, &opened) => {}
                result => {
                    context.error = Some(result.err().unwrap_or_else(|| {
                        io::Error::new(
                            io::ErrorKind::WouldBlock,
                            format!(
                                "database descriptor {} does not match the captured snapshot",
                                path.display()
                            ),
                        )
                    }));
                    return ffi::SQLITE_CANTOPEN;
                }
            }
            ptr::write(
                out.cast::<ReadFile>(),
                ReadFile {
                    base: ffi::sqlite3_file { pMethods: &METHODS },
                    file,
                    context,
                },
            );
            if !out_flags.is_null() {
                *out_flags = ffi::SQLITE_OPEN_READONLY;
            }
            ffi::SQLITE_OK
        }
        Err(error) => {
            context.error = Some(error);
            ffi::SQLITE_CANTOPEN
        }
    }
}

unsafe extern "C" fn close(file: *mut ffi::sqlite3_file) -> c_int {
    (*file).pMethods = ptr::null();
    ptr::drop_in_place(file.cast::<ReadFile>());
    ffi::SQLITE_OK
}

unsafe extern "C" fn read(
    file: *mut ffi::sqlite3_file,
    out: *mut c_void,
    count: c_int,
    offset: i64,
) -> c_int {
    if count < 0 || offset < 0 || offset.checked_add(i64::from(count)).is_none() {
        return ffi::SQLITE_IOERR_READ;
    }
    let h = handle(file);
    // SQLite may supply uninitialized page-cache storage. Never form a Rust
    // byte slice before pread has initialized it.
    let count = count as usize;
    let mut done = 0;
    while done < count {
        let n = libc::pread(
            h.file.as_raw_fd(),
            out.cast::<u8>().add(done).cast(),
            count - done,
            offset + done as i64,
        );
        if n > 0 {
            done += n as usize;
        } else if n == 0 {
            ptr::write_bytes(out.cast::<u8>().add(done), 0, count - done);
            return ffi::SQLITE_IOERR_SHORT_READ;
        } else {
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::Interrupted {
                (*h.context).error = Some(error);
                return ffi::SQLITE_IOERR_READ;
            }
        }
    }
    ffi::SQLITE_OK
}
unsafe extern "C" fn write(_: *mut ffi::sqlite3_file, _: *const c_void, _: c_int, _: i64) -> c_int {
    ffi::SQLITE_READONLY
}
unsafe extern "C" fn truncate(_: *mut ffi::sqlite3_file, _: i64) -> c_int {
    ffi::SQLITE_READONLY
}
unsafe extern "C" fn sync(_: *mut ffi::sqlite3_file, _: c_int) -> c_int {
    ffi::SQLITE_READONLY
}
unsafe extern "C" fn delete(_: *mut ffi::sqlite3_vfs, _: *const c_char, _: c_int) -> c_int {
    ffi::SQLITE_READONLY
}
unsafe extern "C" fn size(file: *mut ffi::sqlite3_file, out: *mut i64) -> c_int {
    let h = handle(file);
    match h.file.metadata() {
        Ok(metadata) => {
            *out = metadata.len() as i64;
            ffi::SQLITE_OK
        }
        Err(error) => {
            (*h.context).error = Some(error);
            ffi::SQLITE_IOERR_FSTAT
        }
    }
}
// immutable=1 bypasses SQLite's locking protocol entirely. These callbacks
// report failure if that invariant changes; they never acquire or fake a lock.
unsafe extern "C" fn lock(_: *mut ffi::sqlite3_file, _: c_int) -> c_int {
    ffi::SQLITE_IOERR_LOCK
}
unsafe extern "C" fn unlock(_: *mut ffi::sqlite3_file, _: c_int) -> c_int {
    ffi::SQLITE_IOERR_UNLOCK
}
unsafe extern "C" fn reserved(_: *mut ffi::sqlite3_file, _: *mut c_int) -> c_int {
    ffi::SQLITE_IOERR_CHECKRESERVEDLOCK
}
unsafe extern "C" fn control(_: *mut ffi::sqlite3_file, _: c_int, _: *mut c_void) -> c_int {
    // SQLite probes optional controls during open. NOTFOUND means unsupported,
    // not that a requested operation (including a pragma) was performed.
    ffi::SQLITE_NOTFOUND
}
unsafe extern "C" fn sector(_: *mut ffi::sqlite3_file) -> c_int {
    4096
}
unsafe extern "C" fn characteristics(_: *mut ffi::sqlite3_file) -> c_int {
    0
}

static METHODS: ffi::sqlite3_io_methods = ffi::sqlite3_io_methods {
    iVersion: 1,
    xClose: Some(close),
    xRead: Some(read),
    xWrite: Some(write),
    xTruncate: Some(truncate),
    xSync: Some(sync),
    xFileSize: Some(size),
    xLock: Some(lock),
    xUnlock: Some(unlock),
    xCheckReservedLock: Some(reserved),
    xFileControl: Some(control),
    xSectorSize: Some(sector),
    xDeviceCharacteristics: Some(characteristics),
    xShmMap: None,
    xShmLock: None,
    xShmBarrier: None,
    xShmUnmap: None,
    xFetch: None,
    xUnfetch: None,
};

unsafe extern "C" fn access(
    _: *mut ffi::sqlite3_vfs,
    _: *const c_char,
    _: c_int,
    _: *mut c_int,
) -> c_int {
    // Immutable reads do not probe journals or WAL files. Do not claim that
    // an unexpected existence/permission check succeeded.
    ffi::SQLITE_IOERR_ACCESS
}
unsafe extern "C" fn full_path(
    vfs: *mut ffi::sqlite3_vfs,
    name: *const c_char,
    count: c_int,
    out: *mut c_char,
) -> c_int {
    if name.is_null() || count <= 0 {
        return ffi::SQLITE_CANTOPEN;
    }
    let context = &*((*vfs).pAppData.cast::<Context>());
    let bytes = CStr::from_ptr(name).to_bytes_with_nul();
    if bytes.first() != Some(&b'/')
        || bytes.len() > count as usize
        || &bytes[..bytes.len() - 1] != context.main.as_os_str().as_bytes()
    {
        return ffi::SQLITE_CANTOPEN;
    }
    ptr::copy_nonoverlapping(bytes.as_ptr().cast::<c_char>(), out, bytes.len());
    ffi::SQLITE_OK
}

unsafe extern "C" fn randomness(_: *mut ffi::sqlite3_vfs, count: c_int, out: *mut c_char) -> c_int {
    // This callback uses no filesystem descriptors. SQLite's global PRNG may
    // still seed through the default VFS, independently of this registered VFS.
    let mut done = 0;
    while done < count {
        let n = libc::getrandom(out.add(done as usize).cast(), (count - done) as usize, 0);
        if n > 0 {
            done += n as c_int;
        } else if n == -1 && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
            continue;
        } else {
            break;
        }
    }
    done
}

extern "C" fn sleep(_: *mut ffi::sqlite3_vfs, microseconds: c_int) -> c_int {
    let microseconds = microseconds.max(0);
    std::thread::sleep(std::time::Duration::from_micros(microseconds as u64));
    microseconds
}

unsafe extern "C" fn current_time(_: *mut ffi::sqlite3_vfs, out: *mut f64) -> c_int {
    let Ok(elapsed) = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH) else {
        return ffi::SQLITE_ERROR;
    };
    // SAFETY: SQLite supplies writable, aligned storage for one Julian-day value.
    *out = 2_440_587.5 + elapsed.as_secs_f64() / 86_400.0;
    ffi::SQLITE_OK
}

struct Registered {
    vfs: Box<ffi::sqlite3_vfs>,
    name: CString,
    context: Box<Context>,
}
impl Registered {
    fn new(path: &Path, expected: &Metadata) -> Result<Self, Failure> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let name = CString::new(format!(
            "capyctl-preflight-{}",
            NEXT.fetch_add(1, Ordering::Relaxed)
        ))
        .expect("numeric name");
        let mut context = Box::new(Context {
            main: path.to_path_buf(),
            expected: expected.clone(),
            error: None,
            atime_preserved: true,
        });
        unsafe {
            // SAFETY: boxed VFS/context/name storage remains stable until Drop;
            // inspect closes its connection before unregistering this VFS.
            // No default-VFS delegation, dynamic loader, shared memory or mmap.
            let mut vfs: Box<ffi::sqlite3_vfs> = Box::new(std::mem::zeroed());
            vfs.iVersion = 1;
            vfs.mxPathname = libc::PATH_MAX;
            vfs.szOsFile = std::mem::size_of::<ReadFile>() as c_int;
            vfs.pNext = ptr::null_mut();
            vfs.zName = name.as_ptr();
            vfs.pAppData = (&mut *context as *mut Context).cast();
            vfs.xOpen = Some(open);
            vfs.xDelete = Some(delete);
            vfs.xAccess = Some(access);
            vfs.xFullPathname = Some(full_path);
            vfs.xRandomness = Some(randomness);
            vfs.xSleep = Some(sleep);
            vfs.xCurrentTime = Some(current_time);
            if ffi::sqlite3_vfs_register(&mut *vfs, 0) != ffi::SQLITE_OK {
                return Err(Failure {
                    code: "internal",
                    detail: format!(
                        "cannot register read-only SQLite VFS for {}",
                        path.display()
                    ),
                    exit: 13,
                    atime_preserved: true,
                    store_error: None,
                });
            }
            Ok(Self { vfs, name, context })
        }
    }
}
impl Drop for Registered {
    fn drop(&mut self) {
        // SAFETY: all connections using this VFS have already closed; the
        // registered allocation and its callback context are still alive.
        unsafe {
            ffi::sqlite3_vfs_unregister(&mut *self.vfs);
        }
    }
}

fn authorize(context: AuthContext<'_>) -> Authorization {
    let allowed = match context.action {
        AuthAction::Select | AuthAction::Transaction { .. } => true,
        AuthAction::Read {
            table_name,
            column_name,
        } => {
            // INTEGER PRIMARY KEY reads authorize a synthetic schema-less
            // table read; only the migration table needs that exception.
            (context.database_name.is_none()
                && table_name == "schema_migrations"
                && column_name.is_empty())
                || (context.database_name == Some("main")
                    && match table_name {
                        // Migration 68 compares the grant table's DDL in SQLite;
                        // the inspector returns only a match, never its text or rows.
                        "sqlite_master" => matches!(column_name, "name" | "type" | "sql" | ""),
                        "schema_migrations" => matches!(column_name, "version" | ""),
                        _ => false,
                    })
        }
        AuthAction::Function { function_name } => {
            matches!(function_name, "max" | "coalesce" | "count")
        }
        _ => false,
    };
    if allowed {
        Authorization::Allow
    } else {
        Authorization::Deny
    }
}

#[derive(Debug)]
pub(super) struct Inspection {
    pub metadata: migrations::SchemaMetadata,
    pub atime_preserved: bool,
}

pub(super) fn inspect(path: &Path, expected: &Metadata) -> Result<Inspection, Failure> {
    let mut registered = Registered::new(path, expected)?;
    // URI encoding prevents a filename containing '?' or '#' from injecting
    // options. The caller establishes that the closed main DB is authoritative.
    let mut uri = String::from("file:");
    use std::fmt::Write as _;
    for byte in path.as_os_str().as_bytes() {
        if byte.is_ascii_alphanumeric() || b"/-_.~".contains(byte) {
            uri.push(*byte as char);
        } else {
            write!(&mut uri, "%{byte:02X}").expect("writing a String");
        }
    }
    uri.push_str("?mode=ro&immutable=1");
    let result = (|| -> Result<_, StoreError> {
        let connection = Connection::open_with_flags_and_vfs(
            uri,
            OpenFlags::SQLITE_OPEN_READ_ONLY
                | OpenFlags::SQLITE_OPEN_URI
                | OpenFlags::SQLITE_OPEN_PRIVATE_CACHE
                | OpenFlags::SQLITE_OPEN_NOFOLLOW,
            registered.name.to_str().expect("ASCII VFS name"),
        )?;
        connection.busy_timeout(std::time::Duration::ZERO)?;
        // These settings affect this connection only, never the database.
        connection.execute_batch(
            "PRAGMA temp_store=MEMORY; PRAGMA query_only=ON; PRAGMA trusted_schema=OFF;",
        )?;
        connection.load_extension_disable()?;
        connection.authorizer(Some(authorize));
        connection.execute_batch("BEGIN")?;
        let metadata = migrations::schema_metadata(&connection)?;
        connection.execute_batch("COMMIT")?;
        Ok(metadata)
    })(); // The connection closes before the VFS unregisters.
    if let Some(error) = registered.context.error.take() {
        let mut failure = Failure::io(path_error(path, error));
        failure.atime_preserved = registered.context.atime_preserved;
        return Err(failure);
    }
    match result {
        Ok(metadata) => Ok(Inspection {
            metadata,
            atime_preserved: registered.context.atime_preserved,
        }),
        Err(error) => {
            let mut failure = Failure::store(path, error);
            failure.atime_preserved = registered.context.atime_preserved;
            Err(failure)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::{FileTimes, Permissions};
    use std::os::unix::fs::PermissionsExt;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    fn private_directory() -> tempfile::TempDir {
        let directory = tempfile::tempdir().unwrap();
        fs::set_permissions(directory.path(), Permissions::from_mode(0o700)).unwrap();
        directory
    }

    fn supported_directory() -> Option<tempfile::TempDir> {
        let candidates = std::env::var_os("CAPYCTL_PREFLIGHT_TEST_ROOT")
            .map(PathBuf::from)
            .into_iter()
            .chain([std::env::temp_dir(), PathBuf::from("/dev/shm")]);
        let mut reason = String::from("no writable fixture location");
        for base in candidates {
            let directory = match tempfile::Builder::new()
                .prefix("capyctl-preflight-")
                .tempdir_in(base)
            {
                Ok(directory) => directory,
                Err(error) => {
                    reason = error.to_string();
                    continue;
                }
            };
            fs::set_permissions(directory.path(), Permissions::from_mode(0o700)).unwrap();
            let probe = directory.path().join("probe");
            fs::write(&probe, b"").unwrap();
            fs::set_permissions(&probe, Permissions::from_mode(0o600)).unwrap();
            match open_readonly(&probe) {
                Ok(opened) if opened.atime_preserved => {
                    drop(opened);
                    fs::remove_file(probe).unwrap();
                    return Some(directory);
                }
                Ok(_) => reason = String::from("fixture owner cannot obtain O_NOATIME"),
                Err(error) => reason = error.to_string(),
            }
        }
        eprintln!("skipping supported-filesystem/openat2-dependent test: {reason}");
        None
    }

    // T37: only EPERM on a non-owned file permits a plain-RO retry. Missing
    // openat2, filesystem support, ordinary access, and owned-file failures do not.
    #[test]
    fn noatime_fallback_requires_permission_error_and_foreign_owner() {
        let owner = geteuid().as_raw();
        let foreign = owner.wrapping_add(1);
        assert!(noatime_denied_by_ownership(
            &io::Error::from_raw_os_error(libc::EPERM),
            foreign
        ));
        assert!(!noatime_denied_by_ownership(
            &io::Error::from_raw_os_error(libc::EPERM),
            owner
        ));
        for code in [libc::EACCES, libc::ENOSYS, libc::EOPNOTSUPP, libc::EIO] {
            assert!(!noatime_denied_by_ownership(
                &io::Error::from_raw_os_error(code),
                foreign
            ));
        }
    }

    // T33 T37: corruption is a start-side store fault, not an unavailable
    // environment; only lock/busy SQLite failures request a retry.
    #[test]
    fn sqlite_failures_distinguish_broken_stores_from_retry() {
        for code in [
            ffi::SQLITE_NOTADB,
            ffi::SQLITE_CORRUPT,
            ffi::SQLITE_IOERR,
            ffi::SQLITE_IOERR_SHORT_READ,
            ffi::SQLITE_CANTOPEN,
        ] {
            let failure = Failure::store(
                Path::new("/home/me/store.sqlite3"),
                StoreError::Sql(rusqlite::Error::SqliteFailure(ffi::Error::new(code), None)),
            );
            assert_eq!((failure.code, failure.exit), ("internal", 13));
            assert!(failure.detail.contains("/home/me/store.sqlite3"));
            assert!(failure.atime_preserved);
            assert!(failure.store_error.is_some());
        }
        for code in [ffi::SQLITE_BUSY, ffi::SQLITE_LOCKED] {
            let failure = Failure::store(
                Path::new("/home/me/store.sqlite3"),
                StoreError::Sql(rusqlite::Error::SqliteFailure(ffi::Error::new(code), None)),
            );
            assert_eq!((failure.code, failure.exit), ("inspection_changed", 6));
        }
        let limited = Failure::store(
            Path::new("/home/me/store.sqlite3"),
            StoreError::Sql(rusqlite::Error::SqliteFailure(
                ffi::Error::new(ffi::SQLITE_AUTH),
                None,
            )),
        );
        assert_eq!((limited.code, limited.exit), ("inspection_unavailable", 28));
        assert!(limited.store_error.is_none());
    }

    // T37: required clock and sleep callbacks work without default-VFS
    // delegation, a database handle, or filesystem data access.
    #[test]
    fn required_vfs_clock_and_sleep_callbacks_are_available() {
        let directory = private_directory();
        let registered = Registered::new(
            Path::new("/home/me/store.sqlite3"),
            &fs::metadata(directory.path()).unwrap(),
        )
        .unwrap_or_else(|error| panic!("{}", error.detail));
        let mut now = 0.0;
        let before = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs_f64()
            / 86_400.0
            + 2_440_587.5;
        // SAFETY: callbacks receive valid writable storage and never use vfs.
        assert_eq!(
            unsafe { registered.vfs.xCurrentTime.unwrap()(ptr::null_mut(), &mut now) },
            ffi::SQLITE_OK
        );
        let after = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs_f64()
            / 86_400.0
            + 2_440_587.5;
        assert!((before..=after).contains(&now));
        // SAFETY: xSleep ignores its VFS argument and accepts zero delay.
        assert_eq!(
            unsafe { registered.vfs.xSleep.unwrap()(ptr::null_mut(), 0) },
            0
        );
    }

    // T37: a normal read can update only atime; the fallback must not
    // report its own permitted metadata change as concurrent writing.
    #[test]
    fn file_signature_ignores_only_read_access_time_changes() {
        use std::io::Read;
        let Some(directory) = supported_directory() else {
            return;
        };
        let path = directory.path().join("store");
        fs::write(&path, b"read-only contents").unwrap();
        fs::set_permissions(&path, Permissions::from_mode(0o600)).unwrap();
        let mut file = File::open(&path).unwrap();
        file.set_times(FileTimes::new().set_accessed(UNIX_EPOCH + Duration::from_secs(1)))
            .unwrap();
        let before = file.metadata().unwrap();
        let mut byte = [0];
        file.read_exact(&mut byte).unwrap();
        let after = file.metadata().unwrap();
        if (before.atime(), before.atime_nsec()) == (after.atime(), after.atime_nsec()) {
            eprintln!(
                "skipping atime-change assertion: fixture mount preserves atime on plain reads"
            );
        } else {
            assert!(same(&before, &after));
        }
        fs::set_permissions(&path, Permissions::from_mode(0o400)).unwrap();
        assert!(!same(&before, &file.metadata().unwrap()));
    }

    // T33 T37: exercise real non-owner O_NOATIME refusal in a separate,
    // unprivileged process when the runner can create that fixture.
    #[test]
    fn non_owner_fallback_reports_atime_even_for_invalid_sqlite() {
        use std::os::unix::process::CommandExt;
        const CHILD_FIXTURE: &str = "CAPYCTL_PREFLIGHT_NONOWNER_FIXTURE";
        if let Some(path) = std::env::var_os(CHILD_FIXTURE) {
            use std::io::Read;
            let path = PathBuf::from(path);
            let before = match metadata(&path) {
                Ok(before) => before,
                Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
                    eprintln!(
                        "skipping non-owner fixture: reader cannot traverse fixture ancestors"
                    );
                    return;
                }
                Err(error) => panic!("cannot stat non-owner fixture: {error}"),
            };
            let mut opened = open_readonly(&path).unwrap();
            assert!(!opened.atime_preserved);
            let mut byte = [0];
            opened.file.read_exact(&mut byte).unwrap();
            assert!(same(&before, &metadata(&path).unwrap()));
            let failure = inspect(&path, &before).expect_err("not a SQLite database");
            assert_eq!((failure.code, failure.exit), ("internal", 13));
            assert!(!failure.atime_preserved);
            assert!(same(&before, &metadata(&path).unwrap()));
            return;
        }
        if !geteuid().is_root() {
            eprintln!("skipping non-owner subprocess fixture: requires a privileged fixture owner");
            return;
        }
        let Some(directory) = supported_directory() else {
            return;
        };
        let path = directory.path().join("invalid.sqlite3");
        fs::write(&path, [0x5a; 8192]).unwrap();
        fs::set_permissions(&path, Permissions::from_mode(0o644)).unwrap();
        File::open(&path)
            .unwrap()
            .set_times(FileTimes::new().set_accessed(UNIX_EPOCH + Duration::from_secs(1)))
            .unwrap();
        let uid = nix::unistd::Uid::from_raw(65534);
        if let Err(error) = nix::unistd::chown(directory.path(), Some(uid), None) {
            eprintln!("skipping non-owner subprocess fixture: cannot transfer private directory ownership: {error}");
            return;
        }
        let module = module_path!().split_once("::").unwrap().1;
        let result = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                &format!("{module}::non_owner_fallback_reports_atime_even_for_invalid_sqlite"),
                "--nocapture",
            ])
            .env(CHILD_FIXTURE, &path)
            .uid(uid.as_raw())
            .gid(65534)
            .status();
        match result {
            Ok(status) => assert!(status.success(), "non-owner fallback subprocess failed: {status}"),
            Err(error) => eprintln!("skipping non-owner subprocess fixture: cannot launch test executable as fixture reader: {error}"),
        }
    }

    // T33 T37: invalid on-disk input uses the same store-fault class as
    // start, preserving contents and the claimed atime guarantee.
    #[test]
    fn immutable_inspection_classifies_invalid_database_as_internal() {
        let Some(directory) = supported_directory() else {
            return;
        };
        let path = directory.path().join("invalid.sqlite3");
        fs::write(&path, [0x5a; 8192]).unwrap();
        fs::set_permissions(&path, Permissions::from_mode(0o600)).unwrap();
        File::open(&path)
            .unwrap()
            .set_times(FileTimes::new().set_accessed(UNIX_EPOCH + Duration::from_secs(1)))
            .unwrap();
        let before = metadata(&path).unwrap();
        let failure = inspect(&path, &before).expect_err("invalid database");
        assert_eq!((failure.code, failure.exit), ("internal", 13));
        assert!(failure.atime_preserved);
        let after = metadata(&path).unwrap();
        assert!(same(&before, &after));
        assert_eq!(
            (before.atime(), before.atime_nsec()),
            (after.atime(), after.atime_nsec())
        );
    }

    // T37: descendants must identify the same rejected intermediate link
    // without ever resolving its suffix, including a nonexistent suffix.
    #[test]
    fn metadata_names_the_rejected_symbolic_link_consistently() {
        let directory = private_directory();
        let link = directory.path().join("link");
        std::os::unix::fs::symlink("missing-target", &link).unwrap();
        let first = metadata(&link.join("child")).unwrap_err();
        let second = metadata(&link.join("other/descendant")).unwrap_err();
        assert_eq!(first.kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(first.to_string(), second.to_string());
        assert!(first.to_string().contains(&link.display().to_string()));
        let failure = Failure::io(first);
        assert_eq!((failure.code, failure.exit), ("invalid_config", 2));
        assert!(failure.atime_preserved);
    }

    // T37: refuse server-maintained or unknown access metadata before reads,
    // rather than discovering a broken guarantee after changing atime.
    #[test]
    fn noatime_classification_is_explicit_and_conservative() {
        for local in [
            0xef53,
            0x5846_5342,
            0x9123_683e,
            0x0102_1994,
            0x8584_58f6,
            0xf2f5_2010,
        ] {
            assert!(noatime_filesystem_supported(local));
        }
        for unsupported in [0x6969, 0xff53_4d42, 0x6573_5546, 0x794c_7630, 0] {
            assert!(
                !noatime_filesystem_supported(unsupported),
                "{unsupported:x}"
            );
        }
        let failure = Failure::io(io::Error::new(io::ErrorKind::Unsupported, "no data read"));
        assert_eq!(failure.code, "inspection_unavailable");
        assert_eq!(failure.exit, 28);
        let failure = Failure::io(io::Error::from_raw_os_error(libc::ENOTDIR));
        assert_eq!(failure.code, "invalid_config");
        assert_eq!(failure.exit, 2);
        let failure = Failure::io(io::Error::from_raw_os_error(libc::ELOOP));
        assert_eq!(failure.code, "inspection_changed");
        assert_eq!(failure.exit, 6);
        let failure = Failure::io(io::Error::from_raw_os_error(libc::EIO));
        assert_eq!(failure.code, "internal");
        assert_eq!(failure.exit, 13);
    }

    // T33 T37: SQLite hands xRead uninitialized storage; short reads must
    // initialize the complete output, including the required zero-filled tail.
    #[test]
    fn raw_sqlite_read_initializes_a_short_page() {
        use std::io::Write;
        let mut file = tempfile::tempfile().unwrap();
        file.write_all(b"abc").unwrap();
        let mut context = Context {
            main: PathBuf::new(),
            expected: file.metadata().unwrap(),
            error: None,
            atime_preserved: true,
        };
        let mut handle = ReadFile {
            base: ffi::sqlite3_file { pMethods: &METHODS },
            file,
            context: &mut context,
        };
        let mut out = [std::mem::MaybeUninit::<u8>::uninit(); 8];
        let result = unsafe { read(&mut handle.base, out.as_mut_ptr().cast(), 8, 0) };
        assert_eq!(result, ffi::SQLITE_IOERR_SHORT_READ);
        assert_eq!(
            out.map(|byte| unsafe { byte.assume_init() }),
            *b"abc\0\0\0\0\0"
        );
        assert!(context.error.is_none());
    }

    // T04 T37: self is a procfs symlink, not a permitted evidence shortcut.
    #[test]
    fn proc_evidence_rejects_links_before_reading() {
        if let Err(error) = proc_file(Path::new("locks")) {
            eprintln!("skipping procfs/openat2-dependent test: {error}");
            return;
        }
        let error = proc_file(Path::new("self/status")).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Unsupported);
        assert!(proc_file(Path::new("../etc/passwd")).is_err());
    }

    // T37: flags/query_only are not the write boundary; every VFS mutation
    // entry point rejects even when called directly.
    #[test]
    fn vfs_rejects_mutation_and_file_backed_temporary_creation() {
        unsafe {
            assert_eq!(
                write(ptr::null_mut(), ptr::null(), 0, 0),
                ffi::SQLITE_READONLY
            );
            assert_eq!(truncate(ptr::null_mut(), 0), ffi::SQLITE_READONLY);
            assert_eq!(sync(ptr::null_mut(), 0), ffi::SQLITE_READONLY);
            assert_eq!(
                delete(ptr::null_mut(), ptr::null(), 0),
                ffi::SQLITE_READONLY
            );
            assert_eq!(
                lock(ptr::null_mut(), ffi::SQLITE_LOCK_SHARED),
                ffi::SQLITE_IOERR_LOCK
            );
            assert_eq!(
                unlock(ptr::null_mut(), ffi::SQLITE_LOCK_NONE),
                ffi::SQLITE_IOERR_UNLOCK
            );
            assert_eq!(
                reserved(ptr::null_mut(), ptr::null_mut()),
                ffi::SQLITE_IOERR_CHECKRESERVEDLOCK
            );
            assert_eq!(
                access(
                    ptr::null_mut(),
                    ptr::null(),
                    ffi::SQLITE_ACCESS_EXISTS,
                    ptr::null_mut()
                ),
                ffi::SQLITE_IOERR_ACCESS
            );
        }
        let fixture = private_directory();
        let mut registered = Registered::new(
            Path::new("/home/me/state/server/srv.sqlite3"),
            &metadata(fixture.path()).unwrap(),
        )
        .unwrap_or_else(|e| panic!("{}", e.detail));
        let mut storage = std::mem::MaybeUninit::<ReadFile>::uninit();
        let result = unsafe {
            open(
                &mut *registered.vfs,
                ptr::null(),
                storage.as_mut_ptr().cast(),
                ffi::SQLITE_OPEN_READWRITE | ffi::SQLITE_OPEN_CREATE | ffi::SQLITE_OPEN_TEMP_DB,
                ptr::null_mut(),
            )
        };
        assert_eq!(result, ffi::SQLITE_READONLY);
        for suffix in ["-wal", "-shm", "-journal"] {
            let name = CString::new(format!("/home/me/state/server/srv.sqlite3{suffix}")).unwrap();
            assert_eq!(
                unsafe {
                    open(
                        &mut *registered.vfs,
                        name.as_ptr(),
                        storage.as_mut_ptr().cast(),
                        ffi::SQLITE_OPEN_READONLY | ffi::SQLITE_OPEN_MAIN_DB,
                        ptr::null_mut(),
                    )
                },
                ffi::SQLITE_CANTOPEN
            );
        }
        assert!(registered.context.error.is_none());
    }

    // T33 T37: the real migration stamp is an INTEGER PRIMARY KEY. Its
    // synthetic schema-less table read must not bypass other authorizer rules.
    #[test]
    fn authorizer_allows_only_compatibility_metadata() {
        let current = migrations::latest_version();
        for declaration in [
            "CREATE TABLE schema_migrations(version INTEGER);",
            "CREATE TABLE schema_migrations(version INTEGER PRIMARY KEY);",
        ] {
            for (stamp, lineage) in [
                (0, false),
                (58, false),
                (59, false),
                (current, true),
                (current + 1, true),
            ] {
                let connection = Connection::open_in_memory().unwrap();
                connection.execute_batch(declaration).unwrap();
                connection
                    .execute("INSERT INTO schema_migrations VALUES(?1)", [stamp])
                    .unwrap();
                connection
                    .execute_batch("CREATE TABLE private_data(secret);")
                    .unwrap();
                if lineage {
                    connection
                        .execute_batch(
                            "CREATE TABLE ui_sessions(id); CREATE TABLE ui_signin_links(id);",
                        )
                        .unwrap();
                }
                connection.authorizer(Some(authorize));
                connection.execute_batch("BEGIN").unwrap();
                assert_eq!(
                    migrations::schema_metadata(&connection).unwrap(),
                    migrations::SchemaMetadata {
                        stamp,
                        incompatible_lineage: if stamp == 59 {
                            Some(migrations::IncompatibleLineage::MissingBrowserAuth)
                        } else if stamp == current {
                            Some(migrations::IncompatibleLineage::DesktopGrantsSchema)
                        } else {
                            None
                        },
                    },
                    "{declaration} stamp={stamp}"
                );
                connection.execute_batch("COMMIT").unwrap();
                for sql in [
                    "ATTACH ':memory:' AS extra",
                    "SELECT * FROM private_data",
                    "SELECT COUNT(*) FROM private_data",
                    "SELECT rootpage FROM sqlite_master",
                    "SELECT random()",
                    "SELECT load_extension('unavailable')",
                    "UPDATE schema_migrations SET version=66",
                    "PRAGMA journal_mode=WAL",
                    "PRAGMA query_only=OFF",
                    "PRAGMA temp_store=FILE",
                    "PRAGMA trusted_schema=ON",
                    "CREATE TEMP TABLE scratch(value)",
                ] {
                    assert!(connection.execute_batch(sql).is_err(), "{sql}");
                }
            }
        }
    }

    // T33 T37: exercise the actual immutable VFS, not just the authorizer,
    // for ordinary and INTEGER PRIMARY KEY stamps across compatibility states.
    #[test]
    fn immutable_inspection_reads_only_main_database_metadata() {
        let Some(directory) = supported_directory() else {
            return;
        };
        let image = directory.path().join("image");
        fs::create_dir(&image).unwrap();
        fs::set_permissions(&image, std::os::unix::fs::PermissionsExt::from_mode(0o700)).unwrap();
        let path = image.join("store?#.sqlite3");
        let current = migrations::latest_version();
        for declaration in [
            "CREATE TABLE schema_migrations(version INTEGER);",
            "CREATE TABLE schema_migrations(version INTEGER PRIMARY KEY);",
        ] {
            for stamp in [0, 58, 59, current, current + 1] {
                for lineage in [false, true] {
                    let connection = Connection::open(&path).unwrap();
                    connection.execute_batch(declaration).unwrap();
                    connection
                        .execute("INSERT INTO schema_migrations VALUES(?1)", [stamp])
                        .unwrap();
                    if lineage {
                        connection
                            .execute_batch(
                                "CREATE TABLE ui_sessions(id); CREATE TABLE ui_signin_links(id);",
                            )
                            .unwrap();
                    }
                    connection.close().unwrap();
                    fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o600))
                        .unwrap();
                    File::open(&path)
                        .unwrap()
                        .set_times(
                            FileTimes::new().set_accessed(UNIX_EPOCH + Duration::from_secs(1)),
                        )
                        .unwrap();
                    let before = metadata(&path).unwrap();
                    let actual =
                        inspect(&path, &before).unwrap_or_else(|error| panic!("{}", error.detail));
                    assert_eq!(
                        actual.metadata,
                        migrations::SchemaMetadata {
                            stamp,
                            incompatible_lineage: if (59..=current).contains(&stamp) && !lineage {
                                Some(migrations::IncompatibleLineage::MissingBrowserAuth)
                            } else if stamp == current {
                                Some(migrations::IncompatibleLineage::DesktopGrantsSchema)
                            } else {
                                None
                            },
                        },
                        "{declaration} stamp={stamp} lineage={lineage}"
                    );
                    assert!(same(&before, &metadata(&path).unwrap()));
                    assert!(actual.atime_preserved);
                    let after = metadata(&path).unwrap();
                    assert_eq!(
                        (before.atime(), before.atime_nsec()),
                        (after.atime(), after.atime_nsec())
                    );
                    if stamp == current && lineage {
                        // Temporarily substitute B and then restore A: matching
                        // outer stats must never authorize reading B's image.
                        let saved = directory.path().join("saved.sqlite3");
                        fs::rename(&image, &saved).unwrap();
                        fs::create_dir(&image).unwrap();
                        fs::set_permissions(
                            &image,
                            std::os::unix::fs::PermissionsExt::from_mode(0o700),
                        )
                        .unwrap();
                        fs::write(&path, b"substituted database").unwrap();
                        let replacement = metadata(&path).unwrap();
                        let failure = inspect(&path, &before).expect_err("snapshot mismatch");
                        assert_eq!(failure.code, "inspection_changed");
                        assert_eq!(failure.exit, 6);
                        assert!(same(&replacement, &metadata(&path).unwrap()));
                        fs::remove_file(&path).unwrap();
                        fs::remove_dir(&image).unwrap();
                        fs::rename(saved, &image).unwrap();
                        assert!(same(&before, &metadata(&path).unwrap()));
                    }
                    for suffix in ["-wal", "-shm", "-journal"] {
                        let sidecar = path.with_file_name(format!("store?#.sqlite3{suffix}"));
                        assert_eq!(
                            metadata(&sidecar).unwrap_err().kind(),
                            io::ErrorKind::NotFound
                        );
                    }
                    fs::remove_file(&path).unwrap();
                }
            }
        }
    }

    // T33 T37: matching names are insufficient when a file was replaced or
    // metadata changed during inspection.
    #[test]
    fn file_observations_detect_replacement_and_metadata_changes() {
        let directory = private_directory();
        let path = directory.path().join("store");
        fs::write(&path, b"one").unwrap();
        let before = fs::symlink_metadata(&path).unwrap();
        assert!(same(&before, &metadata(&path).unwrap()));
        fs::write(&path, b"longer").unwrap();
        assert!(!same(&before, &metadata(&path).unwrap()));
        fs::remove_file(&path).unwrap();
        fs::write(&path, b"one").unwrap();
        assert!(!same(&before, &metadata(&path).unwrap()));
    }
}
