//! ADR 0052 §5: pin directories, never follow links, and compare the selected
//! file again immediately before publishing a private, synced replacement.
use super::{error, Result};
use keystone_adapters::owner_only::{check, system_private_group};
use nix::unistd::geteuid;
use std::{
    fs::{self, File, OpenOptions, Permissions},
    io::{ErrorKind, Read, Write},
    os::{
        fd::AsRawFd,
        unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    },
    path::{Component, Path, PathBuf},
};

pub const LIMIT: usize = 1024 * 1024;
pub fn unsafe_file(path: &Path) -> crate::output::StructuredError {
    error(
        "harness_storage_unsafe",
        format!(
            "Cannot safely edit {}. Check ownership, permissions, links and file syntax.",
            path.display()
        ),
    )
}
pub fn conflict(path: &Path, field: &str) -> crate::output::StructuredError {
    error("harness_config_conflict", format!("{}: {field} differs. Resolve the conflict or review a backup and replace it with --force.", path.display()))
}
fn io_error(path: &Path) -> crate::output::StructuredError {
    error(
        "internal",
        format!("Could not write or sync {}.", path.display()),
    )
}
fn pinned(dir: &File) -> PathBuf {
    PathBuf::from(format!("/proc/self/fd/{}", dir.as_raw_fd()))
}
fn directory(path: &Path, create: bool, private: bool) -> Result<Option<File>> {
    let fail = || unsafe_file(path);
    if !path.is_absolute() {
        return Err(fail());
    }
    let uid = geteuid().as_raw();
    let mut current = File::open("/").map_err(|_| fail())?;
    for component in path.components() {
        if component == Component::RootDir {
            continue;
        }
        let Component::Normal(name) = component else {
            return Err(fail());
        };
        let next = pinned(&current).join(name);
        let open = || {
            OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
                .open(&next)
        };
        current = match open() {
            Ok(file) => file,
            Err(e) if e.kind() == ErrorKind::NotFound && create => {
                match fs::DirBuilder::new().mode(0o700).create(&next) {
                    Ok(()) => current.sync_all().map_err(|_| io_error(path))?,
                    Err(e) if e.kind() == ErrorKind::AlreadyExists => (),
                    Err(_) => return Err(io_error(path)),
                }
                open().map_err(|_| fail())?
            }
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            Err(_) => return Err(fail()),
        };
        let m = current.metadata().map_err(|_| fail())?;
        if check(&m, &[0, uid], &system_private_group).is_err()
            && !(m.uid() == 0 && m.mode() & libc::S_ISVTX != 0)
        {
            return Err(fail());
        }
    }
    let m = current.metadata().map_err(|_| fail())?;
    if m.uid() != uid || private && m.mode() & 0o7777 != 0o700 {
        return Err(fail());
    }
    Ok(Some(current))
}
pub fn present(path: &Path) -> Result<bool> {
    let fail = || unsafe_file(path);
    let Some(dir) = directory(path.parent().ok_or_else(fail)?, false, false)? else {
        return Ok(false);
    };
    match fs::symlink_metadata(pinned(&dir).join(path.file_name().ok_or_else(fail)?)) {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
        Err(_) => Err(fail()),
    }
}
pub fn lock(path: &Path) -> Result<File> {
    let dir = directory(path, true, true)?.expect("created directory");
    dir.try_lock().map_err(|_| {
        error(
            "harness_config_conflict",
            "Another harness command is running; retry.",
        )
    })?;
    Ok(dir)
}

#[derive(PartialEq, Eq, Clone, Copy)]
struct Stamp(u64, u64, i64, i64, u32);
impl From<&fs::Metadata> for Stamp {
    fn from(m: &fs::Metadata) -> Self {
        Self(
            m.dev(),
            m.ino(),
            m.ctime(),
            m.ctime_nsec(),
            m.mode() & 0o7777,
        )
    }
}
pub struct Image {
    pub path: PathBuf,
    pub bytes: Option<Vec<u8>>,
    stamp: Option<Stamp>,
    private: bool,
}
impl Image {
    pub fn read(path: &Path, private: bool) -> Result<Self> {
        Self::load(path, private, false)
    }
    pub fn read_for_unlink(path: &Path) -> Result<Self> {
        Self::load(path, true, true)
    }
    fn load(path: &Path, private: bool, unlink: bool) -> Result<Self> {
        let fail = || unsafe_file(path);
        let mut image = Self {
            path: path.into(),
            stamp: None,
            bytes: None,
            private,
        };
        let Some(dir) = directory(path.parent().ok_or_else(fail)?, false, private)? else {
            return Ok(image);
        };
        let name = pinned(&dir).join(path.file_name().ok_or_else(fail)?);
        let file = match OpenOptions::new()
            .read(true)
            .custom_flags(
                libc::O_NOFOLLOW | libc::O_NONBLOCK | if unlink { libc::O_PATH } else { 0 },
            )
            .open(&name)
        {
            Ok(f) => f,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(image),
            Err(_) => return Err(fail()),
        };
        let m = file.metadata().map_err(|_| fail())?;
        if !m.is_file()
            || m.uid() != geteuid().as_raw()
            || m.nlink() != 1
            || !unlink
                && (check(&m, &[geteuid().as_raw()], &system_private_group).is_err()
                    || private && m.mode() & 0o7777 != 0o600
                    || m.len() > LIMIT as u64)
        {
            return Err(fail());
        }
        if unlink {
            image.stamp = Some(Stamp::from(&m));
            image.bytes = Some(Vec::new());
            image.check_at(&name)?;
            return Ok(image);
        }
        let mut bytes = Vec::with_capacity(m.len() as usize);
        file.take(LIMIT as u64 + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| fail())?;
        if bytes.len() > LIMIT {
            return Err(fail());
        }
        image.stamp = Some(Stamp::from(&m));
        image.bytes = Some(bytes);
        image.check_at(&name)?;
        Ok(image)
    }
    pub fn mode(&self) -> u32 {
        self.stamp.map_or(0o600, |s| s.4)
    }
    pub fn private(&self) -> bool {
        self.private
    }
    fn check_at(&self, name: &Path) -> Result<()> {
        let actual = match fs::symlink_metadata(name) {
            Ok(m) => Some(Stamp::from(&m)),
            Err(e) if e.kind() == ErrorKind::NotFound => None,
            Err(_) => return Err(unsafe_file(&self.path)),
        };
        if actual != self.stamp {
            return Err(error(
                "harness_config_conflict",
                format!("{} changed during set-up; retry.", self.path.display()),
            ));
        }
        Ok(())
    }
    pub fn check(&self) -> Result<()> {
        let parent = self.path.parent().ok_or_else(|| unsafe_file(&self.path))?;
        match directory(parent, false, self.private)? {
            Some(dir) => self.check_at(&pinned(&dir).join(self.path.file_name().unwrap())),
            None if self.stamp.is_none() => Ok(()),
            None => Err(conflict(&self.path, "parent directory")),
        }
    }
    pub fn replace(&self, bytes: Option<&[u8]>, mode: u32) -> Result<()> {
        let fail = || io_error(&self.path);
        if self.bytes.as_deref() == bytes && (bytes.is_none() || self.mode() == mode) {
            return self.check();
        }
        let parent = self.path.parent().ok_or_else(fail)?;
        let dir = directory(parent, true, self.private)?.expect("created directory");
        let dir_path = pinned(&dir);
        let name = dir_path.join(self.path.file_name().ok_or_else(fail)?);
        if let Some(bytes) = bytes {
            if bytes.len() > LIMIT {
                return Err(unsafe_file(&self.path));
            }
            let mut tmp = tempfile::NamedTempFile::new_in(&dir_path).map_err(|_| fail())?;
            tmp.write_all(bytes)
                .and_then(|_| tmp.as_file().set_permissions(Permissions::from_mode(mode)))
                .and_then(|_| tmp.as_file().sync_all())
                .map_err(|_| fail())?;
            self.check_at(&name)?;
            if self.stamp.is_none() {
                tmp.persist_noclobber(&name)
            } else {
                tmp.persist(&name)
            }
            .map_err(|_| fail())?;
        } else {
            self.check_at(&name)?;
            fs::remove_file(name).map_err(|_| fail())?;
        }
        dir.sync_all().map_err(|_| fail())
    }
}
