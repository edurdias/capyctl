//! Protected, supported scratch for read-only preflight and role-stop tests.
use std::fs::{self, OpenOptions};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

pub(crate) fn filesystem_magic(path: &Path) -> u64 {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_PATH | libc::O_NOFOLLOW)
        .open(path)
        .unwrap();
    nix::sys::statfs::fstatfs(&file)
        .unwrap()
        .filesystem_type()
        .0 as u64
        & 0xffff_ffff
}

pub(crate) fn protected_fixture(supported: bool) -> Option<tempfile::TempDir> {
    let bases = [
        std::env::var_os("KEYSTONE_PREFLIGHT_TEST_ROOT").map(PathBuf::from),
        std::env::var_os("CARGO_TARGET_TMPDIR").map(PathBuf::from),
        Some(PathBuf::from(env!("CARGO_TARGET_TMPDIR"))),
        Some(std::env::temp_dir()),
    ];
    let directory = protected_fixture_in(supported, bases.into_iter().flatten());
    require_supported_fixture(
        directory,
        supported,
        std::env::var_os("KEYSTONE_PREFLIGHT_ALLOW_MISSING_TEST_ROOT").as_deref()
            == Some(std::ffi::OsStr::new("1")),
    )
}

pub(crate) fn require_supported_fixture(
    directory: Option<tempfile::TempDir>,
    supported: bool,
    allow_missing: bool,
) -> Option<tempfile::TempDir> {
    assert!(
        directory.is_some() || !supported || allow_missing,
        "no protected supported test scratch; set KEYSTONE_PREFLIGHT_TEST_ROOT to \
         protected ext4/XFS/Btrfs/tmpfs/ramfs/F2FS storage, or explicitly opt out \
         with KEYSTONE_PREFLIGHT_ALLOW_MISSING_TEST_ROOT=1"
    );
    directory
}

pub(crate) fn protected_fixture_in(
    supported: bool,
    bases: impl IntoIterator<Item = PathBuf>,
) -> Option<tempfile::TempDir> {
    for base in bases {
        let Ok(directory) = tempfile::Builder::new()
            .prefix("keystone-preflight-")
            .tempdir_in(base)
        else {
            continue;
        };
        fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o700)).unwrap();
        if keystone_launchers::validate_controller_lock_path(
            &directory.path().join("controller.lock"),
        )
        .is_err()
        {
            continue;
        }
        let magic = filesystem_magic(directory.path());
        let local = matches!(
            magic,
            0xef53 | 0x5846_5342 | 0x9123_683e | 0x0102_1994 | 0x8584_58f6 | 0xf2f5_2010
        );
        if local == supported {
            return Some(directory);
        }
    }
    None
}
