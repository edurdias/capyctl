//! Issue #360: immutable SQLite inspection reads only the main database through
//! a strict no-follow, no-atime boundary, without locks or sidecar access.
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
use rusqlite::{ffi, Connection, OpenFlags};

pub(super) struct Failure {
    pub code: &'static str,
    pub detail: String,
    pub exit: u8,
}

impl Failure {
    pub fn io(error: io::Error) -> Self {
        let (code, exit) = match error.kind() {
            io::ErrorKind::PermissionDenied | io::ErrorKind::Unsupported => {
                ("inspection_noatime_unavailable", 6)
            }
            io::ErrorKind::NotFound | io::ErrorKind::WouldBlock => ("inspection_changed", 6),
            io::ErrorKind::NotADirectory => ("unsafe_state_path", 2),
            _ if error.raw_os_error() == Some(libc::ELOOP) => ("inspection_changed", 6),
            _ => ("inspection_io", 13),
        };
        Self {
            code,
            detail: error.to_string(),
            exit,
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
    let anchor = if path.is_absolute() { c"/" } else { c"." };
    let fd = unsafe {
        libc::open(
            anchor.as_ptr(),
            libc::O_PATH | libc::O_DIRECTORY | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    let mut directory = unsafe { File::from_raw_fd(fd) };
    let mut components = path
        .components()
        .filter(|part| !matches!(part, Component::RootDir | Component::CurDir))
        .peekable();
    while let Some(component) = components.next() {
        let name = CString::new(component.as_os_str().as_bytes()).map_err(|_| {
            io::Error::new(io::ErrorKind::InvalidInput, "file path contains a NUL byte")
        })?;
        let fd = unsafe {
            libc::openat(
                directory.as_raw_fd(),
                name.as_ptr(),
                libc::O_PATH | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let next = unsafe { File::from_raw_fd(fd) };
        let metadata = next.metadata()?;
        if components.peek().is_none() {
            return Ok(metadata);
        }
        if metadata.file_type().is_symlink() {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied,
                "unsafe controller state path: it is reached through a symbolic link; name its real path"));
        }
        if !metadata.is_dir() {
            return Err(io::Error::from_raw_os_error(libc::ENOTDIR));
        }
        directory = next;
    }
    directory.metadata()
}

fn open_nofollow(path: &Path, flags: c_int) -> io::Result<File> {
    open_nofollow_at(libc::AT_FDCWD, path, flags, false)
}

fn open_nofollow_at(
    directory: c_int,
    path: &Path,
    flags: c_int,
    same_mount: bool,
) -> io::Result<File> {
    #[repr(C)]
    struct OpenHow {
        flags: u64,
        mode: u64,
        resolve: u64,
    }
    let name = CString::new(path.as_os_str().as_bytes()).map_err(|_| {
        io::Error::new(io::ErrorKind::InvalidInput, "file path contains a NUL byte")
    })?;
    let how = OpenHow {
        flags: flags as u64,
        mode: 0,
        // Linux openat2: reject links anywhere, including raced-in parents.
        resolve: 0x04 | 0x02 | if same_mount { 0x09 } else { 0 },
    };
    let descriptor = unsafe {
        libc::syscall(
            libc::SYS_openat2,
            directory,
            name.as_ptr(),
            &how,
            std::mem::size_of::<OpenHow>(),
        )
    };
    if descriptor < 0 {
        let error = io::Error::last_os_error();
        return Err(
            if matches!(
                error.raw_os_error(),
                Some(libc::ENOSYS | libc::EINVAL | libc::EOPNOTSUPP)
            ) {
                io::Error::new(io::ErrorKind::Unsupported, "the kernel/filesystem cannot provide a strict no-follow descriptor; no fallback was attempted")
            } else {
                error
            },
        );
    }
    // SAFETY: openat2 returned a new owned descriptor with caller-fixed flags.
    Ok(unsafe { File::from_raw_fd(descriptor as c_int) })
}

/// Metadata-only descriptor: no file data access and no advisory lock.
pub(super) fn path_file(path: &Path) -> io::Result<File> {
    open_nofollow(path, libc::O_PATH | libc::O_NOFOLLOW | libc::O_CLOEXEC)
}

pub(super) fn filesystem_magic(file: &File) -> io::Result<u64> {
    let mut filesystem = std::mem::MaybeUninit::<libc::statfs>::uninit();
    if unsafe { libc::fstatfs(file.as_raw_fd(), filesystem.as_mut_ptr()) } == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { filesystem.assume_init() }.f_type as u64)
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
        libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK,
        true,
    )
    .map_err(|error| {
        if matches!(error.raw_os_error(), Some(libc::EXDEV | libc::ELOOP)) {
            io::Error::new(
                io::ErrorKind::Unsupported,
                "kernel evidence crosses a mount or symbolic link",
            )
        } else {
            error
        }
    })?;
    if filesystem_magic(&file)? & 0xffff_ffff != 0x9fa0 || !file.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "kernel evidence is not a regular procfs file",
        ));
    }
    Ok(file)
}

// No fallback: read(2) and pread(2) must not update access metadata.
pub(super) fn open_noatime(path: &Path) -> io::Result<File> {
    let before = metadata(path)?;
    if !before.is_file() || before.nlink() != 1 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "inspection requires a single-link regular file, not a symbolic link",
        ));
    }
    let file = open_nofollow(
        path,
        libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NOATIME | libc::O_CLOEXEC | libc::O_NONBLOCK,
    )?;
    let magic = filesystem_magic(&file)?;
    if !noatime_filesystem_supported(magic) {
        return Err(io::Error::new(io::ErrorKind::Unsupported, format!(
            "strict no-atime access is not guaranteed on filesystem type 0x{magic:x}; no data was read and no fallback was attempted"
        )));
    }
    let after = file.metadata()?;
    if !same(&before, &after) {
        return Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            "inspection file changed while opening",
        ));
    }
    Ok(file)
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
        && a.atime() == b.atime()
        && a.atime_nsec() == b.atime_nsec()
        && a.ctime() == b.ctime()
        && a.ctime_nsec() == b.ctime_nsec()
}

struct Context {
    main: PathBuf,
    expected: Metadata,
    error: Option<io::Error>,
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
    match open_noatime(path) {
        Ok(file) => {
            match file.metadata() {
                Ok(opened) if same(&context.expected, &opened) => {}
                result => {
                    context.error = Some(result.err().unwrap_or_else(|| {
                        io::Error::new(
                            io::ErrorKind::WouldBlock,
                            "database descriptor does not match the captured snapshot",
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
    // Unlike the default unix VFS's /dev/urandom fallback, getrandom has no
    // filesystem access metadata to change.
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
        });
        unsafe {
            // No default VFS delegation: only the callbacks needed for this
            // immutable metadata read are available. In particular there is
            // no dynamic loader, shared memory, mmap, sleep, or clock access.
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
            if ffi::sqlite3_vfs_register(&mut *vfs, 0) != ffi::SQLITE_OK {
                return Err(Failure {
                    code: "inspection_internal",
                    detail: "cannot register read-only SQLite VFS".into(),
                    exit: 13,
                });
            }
            Ok(Self { vfs, name, context })
        }
    }
}
impl Drop for Registered {
    fn drop(&mut self) {
        unsafe {
            ffi::sqlite3_vfs_unregister(&mut *self.vfs);
        }
    }
}

unsafe extern "C" fn authorize(
    _: *mut c_void,
    action: c_int,
    first: *const c_char,
    second: *const c_char,
    database: *const c_char,
    _: *const c_char,
) -> c_int {
    let text = |p: *const c_char| {
        if p.is_null() {
            &b""[..]
        } else {
            CStr::from_ptr(p).to_bytes()
        }
    };
    let allowed = match action {
        ffi::SQLITE_SELECT | ffi::SQLITE_TRANSACTION => true,
        ffi::SQLITE_READ => {
            // T33 T37: INTEGER PRIMARY KEY reads use the rowid, so SQLite
            // also authorizes a synthetic table read with no column or schema.
            // Only this intrinsic for the migration table is needed; ATTACH
            // and temporary-schema creation remain denied on the fresh handle.
            (database.is_null() && text(first) == b"schema_migrations" && text(second).is_empty())
                || (text(database) == b"main"
                    && match text(first) {
                        b"sqlite_master" => matches!(text(second), b"name" | b"type" | b""),
                        b"schema_migrations" => matches!(text(second), b"version" | b""),
                        _ => false,
                    })
        }
        ffi::SQLITE_FUNCTION => matches!(text(second), b"max" | b"coalesce" | b"count"),
        _ => false,
    };
    if allowed {
        ffi::SQLITE_OK
    } else {
        ffi::SQLITE_DENY
    }
}

pub(super) fn inspect(
    path: &Path,
    expected: &Metadata,
) -> Result<migrations::SchemaMetadata, Failure> {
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
        unsafe {
            let db = connection.handle();
            let rc = ffi::sqlite3_db_config(
                db,
                ffi::SQLITE_DBCONFIG_ENABLE_LOAD_EXTENSION,
                0,
                ptr::null_mut::<c_int>(),
            );
            if rc != ffi::SQLITE_OK {
                return Err(StoreError::Sql(rusqlite::Error::SqliteFailure(
                    ffi::Error::new(rc),
                    None,
                )));
            }
            let rc = ffi::sqlite3_set_authorizer(db, Some(authorize), ptr::null_mut());
            if rc != ffi::SQLITE_OK {
                return Err(StoreError::Sql(rusqlite::Error::SqliteFailure(
                    ffi::Error::new(rc),
                    None,
                )));
            }
        }
        connection.execute_batch("BEGIN")?;
        let metadata = migrations::schema_metadata(&connection)?;
        connection.execute_batch("COMMIT")?;
        Ok(metadata)
    })(); // The connection closes before the VFS unregisters.
    if let Some(error) = registered.context.error.take() {
        return Err(Failure::io(error));
    }
    match result {
        Ok(metadata) => Ok(metadata),
        Err(error) => {
            let unexpected = matches!(&error,
                StoreError::Sql(rusqlite::Error::SqliteFailure(code, _))
                    if matches!(code.extended_code & 0xff,
                        ffi::SQLITE_INTERNAL | ffi::SQLITE_NOMEM | ffi::SQLITE_MISUSE | ffi::SQLITE_AUTH)
                        || (code.extended_code & 0xff == ffi::SQLITE_IOERR
                            && code.extended_code != ffi::SQLITE_IOERR_SHORT_READ));
            Err(Failure {
                code: if unexpected {
                    "inspection_internal"
                } else {
                    "inspection_unavailable"
                },
                detail: error.to_string(),
                exit: if unexpected { 13 } else { 6 },
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
        assert_eq!(failure.code, "inspection_noatime_unavailable");
        assert_eq!(failure.exit, 6);
        let failure = Failure::io(io::Error::from_raw_os_error(libc::ENOTDIR));
        assert_eq!(failure.code, "unsafe_state_path");
        assert_eq!(failure.exit, 2);
        let failure = Failure::io(io::Error::from_raw_os_error(libc::ELOOP));
        assert_eq!(failure.code, "inspection_changed");
        assert_eq!(failure.exit, 6);
        let failure = Failure::io(io::Error::from_raw_os_error(libc::EIO));
        assert_eq!(failure.code, "inspection_io");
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
        assert!(proc_file(Path::new("locks")).is_ok());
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
        let fixture = tempfile::tempdir().unwrap();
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
                unsafe {
                    assert_eq!(
                        ffi::sqlite3_set_authorizer(
                            connection.handle(),
                            Some(authorize),
                            ptr::null_mut(),
                        ),
                        ffi::SQLITE_OK
                    );
                }
                connection.execute_batch("BEGIN").unwrap();
                assert_eq!(
                    migrations::schema_metadata(&connection).unwrap(),
                    migrations::SchemaMetadata {
                        stamp,
                        released_v59: (59..=current).contains(&stamp) && lineage,
                    },
                    "{declaration} stamp={stamp}"
                );
                connection.execute_batch("COMMIT").unwrap();
                for sql in [
                    "ATTACH ':memory:' AS extra",
                    "SELECT * FROM private_data",
                    "SELECT COUNT(*) FROM private_data",
                    "SELECT sql FROM sqlite_master",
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
        let directory = ["CAPYCTL_PREFLIGHT_TEST_ROOT", "XDG_RUNTIME_DIR", "HOME"]
            .into_iter()
            .filter_map(std::env::var_os)
            .find_map(|base| {
                let directory = tempfile::Builder::new()
                    .prefix("capyctl-preflight-")
                    .tempdir_in(base)
                    .ok()?;
                let probe = directory.path().join("probe");
                fs::write(&probe, b"").ok()?;
                open_noatime(&probe).ok()?;
                fs::remove_file(probe).ok()?;
                Some(directory)
            })
            .expect("preflight test prerequisite unmet: provide CAPYCTL_PREFLIGHT_TEST_ROOT on supported no-atime storage, or supported HOME/XDG_RUNTIME_DIR");
        let image = directory.path().join("image");
        fs::create_dir(&image).unwrap();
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
                    let before = metadata(&path).unwrap();
                    let actual =
                        inspect(&path, &before).unwrap_or_else(|error| panic!("{}", error.detail));
                    assert_eq!(
                        actual,
                        migrations::SchemaMetadata {
                            stamp,
                            released_v59: (59..=current).contains(&stamp) && lineage,
                        },
                        "{declaration} stamp={stamp} lineage={lineage}"
                    );
                    assert!(same(&before, &metadata(&path).unwrap()));
                    if stamp == current && lineage {
                        // Temporarily substitute B and then restore A: matching
                        // outer stats must never authorize reading B's image.
                        let saved = directory.path().join("saved.sqlite3");
                        fs::rename(&image, &saved).unwrap();
                        fs::create_dir(&image).unwrap();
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
        let directory = tempfile::tempdir().unwrap();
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
