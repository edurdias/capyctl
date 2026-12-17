//! T61: descriptor-relative, no-follow credential handling. Never repair external modes.
use crate::{grammar::DesktopTokenSource, output::StructuredError};
use std::{
    ffi::{CString, OsStr},
    fs::{File, Metadata},
    io::{Read, Write},
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::{ffi::OsStrExt, fs::MetadataExt},
    },
    path::{Component, Path},
};

/// The credential is missing, unreadable or not safely held. `desktop_storage_unsafe`
/// is the closed code the desktop vocabulary gives this; the detail names the rules.
fn refused() -> StructuredError {
    StructuredError {
        code: "desktop_storage_unsafe",
        message: "The desktop credential cannot be stored or read safely here. Use a desktop-user-owned 0700 directory and a regular, single-link 0600 token file without symlinks; never put the token in arguments or environment variables".into(),
        retry_after_ms: None,
    }
}
/// The flag value itself cannot name a credential, whatever the files hold.
fn invalid_source() -> StructuredError {
    StructuredError {
        code: "invalid_request",
        message: "The desktop credential source is not usable: give --token-file a path that names a file, or --token-fd an open descriptor".into(),
        retry_after_ms: None,
    }
}
fn cstr(value: &OsStr) -> Result<CString, StructuredError> {
    CString::new(value.as_bytes()).map_err(|_| invalid_source())
}
fn open_at(
    parent: i32,
    name: &CString,
    flags: i32,
    mode: libc::mode_t,
) -> Result<File, StructuredError> {
    let fd = unsafe {
        libc::openat(
            parent,
            name.as_ptr(),
            flags | libc::O_CLOEXEC | libc::O_NOFOLLOW,
            mode,
        )
    };
    if fd < 0 {
        return Err(refused());
    }
    Ok(unsafe { File::from_raw_fd(fd) })
}
fn owned(metadata: &Metadata, mode: u32) -> bool {
    metadata.uid() == unsafe { libc::geteuid() } && metadata.mode() & 0o7777 == mode
}
fn regular(metadata: &Metadata) -> bool {
    metadata.is_file() && metadata.nlink() == 1 && owned(metadata, 0o600)
}
fn same(a: &Metadata, b: &Metadata) -> bool {
    a.dev() == b.dev() && a.ino() == b.ino()
}
struct Location {
    directory: File,
    name: CString,
}
impl Location {
    fn open(path: &Path) -> Result<Self, StructuredError> {
        let name = cstr(path.file_name().ok_or_else(invalid_source)?)?;
        let parent = path.parent().ok_or_else(invalid_source)?;
        let mut directory = open_at(
            libc::AT_FDCWD,
            &CString::new(".").unwrap(),
            libc::O_RDONLY | libc::O_DIRECTORY,
            0,
        )?;
        for component in parent.components() {
            let name = match component {
                Component::RootDir => OsStr::new("/"),
                Component::CurDir => continue,
                Component::Normal(name) => name,
                Component::ParentDir => OsStr::new(".."),
                Component::Prefix(_) => return Err(refused()),
            };
            directory = open_at(
                directory.as_raw_fd(),
                &cstr(name)?,
                libc::O_RDONLY | libc::O_DIRECTORY,
                0,
            )?;
        }
        let location = Self { directory, name };
        location.validate_directory()?;
        Ok(location)
    }
    fn validate_directory(&self) -> Result<(), StructuredError> {
        let metadata = self.directory.metadata().map_err(|_| refused())?;
        if !metadata.is_dir() || !owned(&metadata, 0o700) {
            return Err(refused());
        }
        Ok(())
    }
    fn check_entry(&self, file: &File) -> Result<(), StructuredError> {
        self.validate_directory()?;
        let metadata = file.metadata().map_err(|_| refused())?;
        let entry = open_at(
            self.directory.as_raw_fd(),
            &self.name,
            libc::O_RDONLY | libc::O_NONBLOCK,
            0,
        )?;
        let entry_metadata = entry.metadata().map_err(|_| refused())?;
        if !regular(&metadata) || !regular(&entry_metadata) || !same(&metadata, &entry_metadata) {
            return Err(refused());
        }
        Ok(())
    }
}

/// No Debug/Serialize implementation: this object owns a secret output descriptor.
pub(super) struct Destination {
    location: Location,
    file: File,
    complete: bool,
}
impl Destination {
    pub(super) fn create(path: &Path) -> Result<Self, StructuredError> {
        let location = Location::open(path)?;
        let file = open_at(
            location.directory.as_raw_fd(),
            &location.name,
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NONBLOCK,
            0o600,
        )?;
        // This is the exclusively created file, never an existing user's
        // file. Honor the promised mode even under a restrictive umask.
        if unsafe { libc::fchmod(file.as_raw_fd(), 0o600) } != 0 {
            return Err(refused());
        }
        let destination = Self {
            location,
            file,
            complete: false,
        };
        destination.location.check_entry(&destination.file)?;
        Ok(destination)
    }
    pub(super) fn deliver(mut self, token: &str) -> Result<(), StructuredError> {
        self.location.check_entry(&self.file)?;
        self.file
            .write_all(token.as_bytes())
            .map_err(|_| refused())?;
        self.file.write_all(b"\n").map_err(|_| refused())?;
        self.file.sync_all().map_err(|_| refused())?;
        self.location.check_entry(&self.file)?;
        self.complete = true;
        Ok(())
    }
}
impl Drop for Destination {
    fn drop(&mut self) {
        if !self.complete && self.location.check_entry(&self.file).is_ok() {
            unsafe {
                libc::unlinkat(
                    self.location.directory.as_raw_fd(),
                    self.location.name.as_ptr(),
                    0,
                );
            }
        }
    }
}

pub(super) fn valid(token: &str) -> bool {
    token.strip_prefix("desktop_").is_some_and(|hex| {
        hex.len() == 64
            && hex
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    })
}
fn read_token(file: &mut File) -> Result<String, StructuredError> {
    let mut token = String::new();
    file.take(75)
        .read_to_string(&mut token)
        .map_err(|_| refused())?;
    let length = token
        .strip_suffix("\r\n")
        .or_else(|| token.strip_suffix('\n'))
        .map_or(token.len(), str::len);
    token.truncate(length);
    if !valid(&token) {
        return Err(refused());
    }
    Ok(token)
}
pub(super) fn read(source: &DesktopTokenSource) -> Result<String, StructuredError> {
    match source {
        DesktopTokenSource::File(path) => {
            let location = Location::open(path)?;
            let mut file = open_at(
                location.directory.as_raw_fd(),
                &location.name,
                libc::O_RDONLY | libc::O_NONBLOCK,
                0,
            )?;
            location.check_entry(&file)?;
            let before = file.metadata().map_err(|_| refused())?;
            let token = read_token(&mut file)?;
            location.check_entry(&file)?;
            let after = file.metadata().map_err(|_| refused())?;
            if before.len() != after.len()
                || before.mtime() != after.mtime()
                || before.mtime_nsec() != after.mtime_nsec()
                || before.ctime() != after.ctime()
                || before.ctime_nsec() != after.ctime_nsec()
            {
                return Err(refused());
            }
            Ok(token)
        }
        DesktopTokenSource::Fd(fd) => {
            let duplicate = unsafe { libc::fcntl(*fd, libc::F_DUPFD_CLOEXEC, 3) };
            if duplicate < 0 {
                return Err(invalid_source());
            }
            let mut file = unsafe { File::from_raw_fd(duplicate) };
            let before = file.metadata().map_err(|_| refused())?;
            // A private inherited pipe has no filesystem path. Named regular
            // descriptors must meet the same directory rules as --token-file.
            let private_pipe =
                before.mode() & libc::S_IFMT == libc::S_IFIFO && owned(&before, 0o600);
            if !regular(&before) && !private_pipe {
                return Err(refused());
            }
            let location = if before.is_file() {
                let path = std::fs::read_link(format!("/proc/self/fd/{}", file.as_raw_fd()))
                    .map_err(|_| refused())?;
                let location = Location::open(&path)?;
                location.check_entry(&file)?;
                Some(location)
            } else {
                None
            };
            let token = read_token(&mut file)?;
            let after = file.metadata().map_err(|_| refused())?;
            if !same(&before, &after)
                || before.mode() != after.mode()
                || before.nlink() != after.nlink()
                || before.uid() != after.uid()
                || (before.is_file()
                    && (before.len() != after.len()
                        || before.mtime_nsec() != after.mtime_nsec()
                        || before.mtime() != after.mtime()
                        || before.ctime() != after.ctime()
                        || before.ctime_nsec() != after.ctime_nsec()))
            {
                return Err(refused());
            }
            if let Some(location) = location {
                location.check_entry(&file)?;
            }
            Ok(token)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{symlink, PermissionsExt};
    fn private() -> tempfile::TempDir {
        let directory = tempfile::tempdir().unwrap();
        std::fs::set_permissions(directory.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        directory
    }
    fn token() -> String {
        format!("desktop_{}", "a".repeat(64))
    }
    // T61: exclusive issuance, private modes and round-trip without repairs.
    #[test]
    fn exclusive_private_delivery() {
        let directory = private();
        let path = directory.path().join("grant");
        Destination::create(&path)
            .unwrap()
            .deliver(&token())
            .unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().mode() & 0o777, 0o600);
        assert_eq!(
            read(&DesktopTokenSource::File(path.clone())).unwrap(),
            token()
        );
        assert!(Destination::create(&path).is_err());
        assert_eq!(
            std::fs::read_to_string(path).unwrap(),
            format!("{}\n", token())
        );
    }
    // T61: preexisting links, permissive files/directories and symlink parents fail closed.
    #[test]
    fn unsafe_paths_are_refused_without_chmod() {
        let directory = private();
        let path = directory.path().join("grant");
        Destination::create(&path)
            .unwrap()
            .deliver(&token())
            .unwrap();
        let link = directory.path().join("link");
        symlink(&path, &link).unwrap();
        assert!(read(&DesktopTokenSource::File(link.clone())).is_err());
        assert!(Destination::create(&link).is_err());
        std::fs::remove_file(&link).unwrap();
        std::fs::hard_link(&path, &link).unwrap();
        assert!(read(&DesktopTokenSource::File(path.clone())).is_err());
        assert!(Destination::create(&link).is_err());
        std::fs::remove_file(link).unwrap();
        for mode in [0o644, 0o660, 0o400, 0o4600] {
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
            assert!(read(&DesktopTokenSource::File(path.clone())).is_err());
            let file = File::open(&path).unwrap();
            assert!(read(&DesktopTokenSource::Fd(file.as_raw_fd())).is_err());
            assert_eq!(std::fs::metadata(&path).unwrap().mode() & 0o7777, mode);
        }
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        for mode in [0o755, 0o770, 0o777] {
            std::fs::set_permissions(directory.path(), std::fs::Permissions::from_mode(mode))
                .unwrap();
            assert!(read(&DesktopTokenSource::File(path.clone())).is_err());
            let file = File::open(&path).unwrap();
            assert!(read(&DesktopTokenSource::Fd(file.as_raw_fd())).is_err());
            assert!(Destination::create(&directory.path().join("new")).is_err());
        }
        std::fs::set_permissions(directory.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let outer = private();
        symlink(directory.path(), outer.path().join("alias")).unwrap();
        assert!(read(&DesktopTokenSource::File(outer.path().join("alias/grant"))).is_err());
        assert!(Destination::create(&outer.path().join("alias/new")).is_err());
    }
    // T61: pinned descriptors detect entry replacement and refuse directories/FIFOs before reading.
    #[test]
    fn entry_replacement_and_nonregular_files_are_refused() {
        let directory = private();
        let path = directory.path().join("grant");
        let destination = Destination::create(&path).unwrap();
        std::fs::rename(&path, directory.path().join("old")).unwrap();
        Destination::create(&path)
            .unwrap()
            .deliver(&token())
            .unwrap();
        assert!(destination.deliver(&token()).is_err());
        assert_eq!(read(&DesktopTokenSource::File(path)).unwrap(), token());
        assert!(read(&DesktopTokenSource::File(directory.path().to_owned())).is_err());
        let fifo = directory.path().join("fifo");
        let name = cstr(fifo.as_os_str()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        assert!(read(&DesktopTokenSource::File(fifo)).is_err());
    }
    // T61: inherited descriptor is not closed by the consumer and secrets are bounded.
    #[test]
    fn inherited_descriptor_and_token_validation() {
        let directory = private();
        let path = directory.path().join("grant");
        Destination::create(&path)
            .unwrap()
            .deliver(&token())
            .unwrap();
        let file = File::open(&path).unwrap();
        assert_eq!(
            read(&DesktopTokenSource::Fd(file.as_raw_fd())).unwrap(),
            token()
        );
        assert!(file.metadata().is_ok());
        for value in [
            "desktop_short".to_owned(),
            format!("{}extra", token()),
            format!("{}\n\n", token()),
        ] {
            std::fs::write(&path, value).unwrap();
            assert!(read(&DesktopTokenSource::File(path.clone())).is_err());
        }
    }

    // T61: an inherited private pipe is a secret handoff, never argv/env.
    #[test]
    fn inherited_private_pipe() {
        let mut descriptors = [-1; 2];
        assert_eq!(
            unsafe { libc::pipe2(descriptors.as_mut_ptr(), libc::O_CLOEXEC) },
            0
        );
        let reader = unsafe { File::from_raw_fd(descriptors[0]) };
        let mut writer = unsafe { File::from_raw_fd(descriptors[1]) };
        writeln!(writer, "{}", token()).unwrap();
        drop(writer);
        assert_eq!(
            read(&DesktopTokenSource::Fd(reader.as_raw_fd())).unwrap(),
            token()
        );
        assert!(reader.metadata().is_ok());
    }

    // T61: owner checks are independent of private mode bits. Only a root
    // test runner can construct a foreign-owned fixture without external files.
    #[test]
    fn foreign_owners_are_refused_when_fixture_chown_is_available() {
        if unsafe { libc::geteuid() } != 0 {
            return;
        }
        let directory = private();
        let path = directory.path().join("grant");
        Destination::create(&path)
            .unwrap()
            .deliver(&token())
            .unwrap();
        let file = File::open(&path).unwrap();
        assert_eq!(unsafe { libc::fchown(file.as_raw_fd(), 65534, !0) }, 0);
        assert!(read(&DesktopTokenSource::File(path.clone())).is_err());
        assert!(read(&DesktopTokenSource::Fd(file.as_raw_fd())).is_err());
        assert_eq!(unsafe { libc::fchown(file.as_raw_fd(), 0, !0) }, 0);
        let parent = File::open(directory.path()).unwrap();
        assert_eq!(unsafe { libc::fchown(parent.as_raw_fd(), 65534, !0) }, 0);
        assert!(read(&DesktopTokenSource::File(path)).is_err());
        assert!(read(&DesktopTokenSource::Fd(file.as_raw_fd())).is_err());
        assert!(Destination::create(&directory.path().join("new")).is_err());
        assert_eq!(unsafe { libc::fchown(parent.as_raw_fd(), 0, !0) }, 0);
    }

    // T61: unsafe or missing credentials are `desktop_storage_unsafe`; only an
    // unusable flag value is `invalid_request`.
    #[test]
    fn credential_failures_are_classified_by_cause() {
        let directory = private();
        let path = directory.path().join("grant");
        let missing = read(&DesktopTokenSource::File(path.clone())).unwrap_err();
        assert_eq!(missing.code, "desktop_storage_unsafe");
        assert!(missing
            .message
            .starts_with("The desktop credential cannot be stored or read safely here."));
        Destination::create(&path)
            .unwrap()
            .deliver(&token())
            .unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(
            read(&DesktopTokenSource::File(path.clone()))
                .unwrap_err()
                .code,
            "desktop_storage_unsafe"
        );
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        std::fs::write(&path, "desktop_short").unwrap();
        assert_eq!(
            read(&DesktopTokenSource::File(path)).unwrap_err().code,
            "desktop_storage_unsafe"
        );
        assert_eq!(
            read(&DesktopTokenSource::Fd(i32::MAX)).unwrap_err().code,
            "invalid_request"
        );
        assert_eq!(
            read(&DesktopTokenSource::File("/".into()))
                .unwrap_err()
                .code,
            "invalid_request"
        );
    }
}
