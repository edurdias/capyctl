use capyctl_controller::OwnedCoordinatorState;
use std::fs;
use std::os::unix::fs::{symlink, MetadataExt, PermissionsExt};
use std::path::Path;

fn state_dir() -> tempfile::TempDir {
    let dir = tempfile::Builder::new()
        .prefix("capyctl-owned-state-")
        .tempdir_in(std::env::var_os("HOME").unwrap())
        .unwrap();
    fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
    dir
}

fn snapshot(dir: &Path) -> (i64, String, i64) {
    let db = rusqlite::Connection::open_with_flags(
        dir.join("srv.sqlite3"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap();
    db.query_row("SELECT epoch, session_id, (SELECT COUNT(*) FROM management_events) FROM coordinator_session", [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap()
}

#[test]
fn contention_cannot_start_session_and_restart_advances_once() {
    let dir = state_dir();
    let first = OwnedCoordinatorState::open(dir.path()).unwrap();
    assert_eq!(first.session().epoch(), 1);
    assert_eq!(first.store().deployment_count().unwrap(), 0);
    let before = snapshot(dir.path());
    assert!(OwnedCoordinatorState::open(dir.path()).is_err());
    assert_eq!(snapshot(dir.path()), before);
    drop(first);
    let second = OwnedCoordinatorState::open(dir.path()).unwrap();
    assert_eq!(second.session().epoch(), 2);
    assert_ne!(second.session().id(), before.1);
    assert_eq!(snapshot(dir.path()).2, before.2 + 1);
}

#[test]
fn malformed_database_failure_releases_lifetime_lock() {
    let dir = state_dir();
    let path = dir.path().join("srv.sqlite3");
    fs::write(&path, b"not sqlite").unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    assert!(OwnedCoordinatorState::open(dir.path()).is_err());
    assert!(
        capyctl_launchers::ControllerLock::acquire(&dir.path().join("controller.lock")).is_ok()
    );
}

#[test]
fn session_failure_rolls_back_and_releases_lock() {
    let dir = state_dir();
    drop(OwnedCoordinatorState::open(dir.path()).unwrap());
    let db = rusqlite::Connection::open(dir.path().join("srv.sqlite3")).unwrap();
    db.execute("UPDATE coordinator_session SET epoch=?1", [i64::MAX])
        .unwrap();
    let before = snapshot(dir.path());
    assert!(matches!(
        OwnedCoordinatorState::open(dir.path()),
        Err(capyctl_controller::OwnedStateError::Session(_))
    ));
    assert_eq!(snapshot(dir.path()), before);
    let lock =
        capyctl_launchers::ControllerLock::acquire(&dir.path().join("controller.lock")).unwrap();
    drop(lock);
    db.execute("UPDATE coordinator_session SET epoch=1", [])
        .unwrap();
    assert_eq!(
        OwnedCoordinatorState::open(dir.path())
            .unwrap()
            .session()
            .epoch(),
        2
    );
}

#[test]
fn losing_contender_preserves_dispatch_and_request_lease() {
    let dir = state_dir();
    let owner = OwnedCoordinatorState::open(dir.path()).unwrap();
    let db = rusqlite::Connection::open(dir.path().join("srv.sqlite3")).unwrap();
    db.execute_batch("INSERT INTO deployments(id,name,kind,desired_state,admission_enabled,suspended,current_generation,schema_version,dispatch_enabled) VALUES('d','d','managed','ready',1,0,1,1,1);
      INSERT INTO request_leases(id,deployment_id,revision,generation,session_id,disposition) VALUES('lease','d',1,1,'test-session','inflight');").unwrap();
    let state = || {
        db.query_row("SELECT dispatch_enabled, (SELECT disposition FROM request_leases WHERE id='lease') FROM deployments WHERE id='d'", [], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))).unwrap()
    };
    let before = snapshot(dir.path());
    assert!(OwnedCoordinatorState::open(dir.path()).is_err());
    assert_eq!(state(), (1, "inflight".into()));
    assert_eq!(snapshot(dir.path()), before);
    drop(owner);
    let _restart = OwnedCoordinatorState::open(dir.path()).unwrap();
    assert_eq!(state(), (0, "uncertain".into()));
}

#[test]
fn unsafe_database_and_sidecars_are_rejected_without_following_or_chmod() {
    for name in [
        "srv.sqlite3",
        "srv.sqlite3-wal",
        "srv.sqlite3-shm",
        "srv.sqlite3-journal",
    ] {
        for kind in ["symlink", "hardlink", "directory", "writable", "readable"] {
            let dir = state_dir();
            let target = dir.path().join("untouched");
            fs::write(&target, b"must remain unchanged").unwrap();
            fs::set_permissions(&target, fs::Permissions::from_mode(0o600)).unwrap();
            let path = dir.path().join(name);
            match kind {
                "symlink" => symlink(&target, &path).unwrap(),
                "hardlink" => fs::hard_link(&target, &path).unwrap(),
                "directory" => fs::create_dir(&path).unwrap(),
                _ => {
                    fs::write(&path, b"unsafe").unwrap();
                    fs::set_permissions(
                        &path,
                        fs::Permissions::from_mode(if kind == "writable" { 0o620 } else { 0o640 }),
                    )
                    .unwrap();
                }
            }
            let before_mode = fs::symlink_metadata(&path).unwrap().mode();
            assert!(
                matches!(
                    OwnedCoordinatorState::open(dir.path()),
                    Err(capyctl_controller::OwnedStateError::Ownership(_))
                ),
                "{name}/{kind} must fail before opening SQLite"
            );
            assert_eq!(fs::read(&target).unwrap(), b"must remain unchanged");
            assert_eq!(fs::metadata(&target).unwrap().mode() & 0o777, 0o600);
            assert_eq!(fs::symlink_metadata(&path).unwrap().mode(), before_mode);
            if name != "srv.sqlite3" {
                assert!(!dir.path().join("srv.sqlite3").exists());
            }
        }
    }
}

#[test]
fn unprotected_or_aliased_state_directory_is_not_modified() {
    let dir = state_dir();
    fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o750)).unwrap();
    assert!(OwnedCoordinatorState::open(dir.path()).is_err());
    assert_eq!(fs::metadata(dir.path()).unwrap().mode() & 0o777, 0o750);
    assert!(!dir.path().join("controller.lock").exists());
    fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
    let alias = dir.path().join("alias");
    symlink(dir.path(), &alias).unwrap();
    assert!(OwnedCoordinatorState::open(&alias).is_err());
    assert!(OwnedCoordinatorState::open(&dir.path().join(".")).is_err());
    assert!(OwnedCoordinatorState::open(Path::new("relative-state")).is_err());
}

#[test]
fn child_process_cannot_start_a_second_session() {
    if let Some(path) = std::env::var_os("CAPYCTL_OWNED_STATE_CHILD_DIR") {
        assert!(OwnedCoordinatorState::open(Path::new(&path)).is_err());
        return;
    }
    let dir = state_dir();
    let _owner = OwnedCoordinatorState::open(dir.path()).unwrap();
    let before = snapshot(dir.path());
    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "child_process_cannot_start_a_second_session"])
        .env("CAPYCTL_OWNED_STATE_CHILD_DIR", dir.path())
        .status()
        .unwrap();
    assert!(status.success());
    assert_eq!(snapshot(dir.path()), before);
}

// T02 T04 T33: the pre-store crash window leaves only private directories and
// the same lock inode. No configuration, key, store or session is generated.
#[test]
fn early_ownership_bootstraps_only_missing_directories_and_reuses_the_inode() {
    use capyctl_controller::ownership::CoordinatorStateLock;
    let root = state_dir();
    let directory = root.path().join("new/server");
    let guard = CoordinatorStateLock::bootstrap(&directory).unwrap();
    assert_eq!(fs::read_dir(&directory).unwrap().count(), 1);
    assert!(!directory.join("srv.sqlite3").exists());
    let lock = directory.join("controller.lock");
    let inode = fs::metadata(&lock).unwrap().ino();
    assert!(CoordinatorStateLock::bootstrap(&directory).is_err());
    drop(guard);
    let next = CoordinatorStateLock::bootstrap(&directory).unwrap();
    assert_eq!(fs::metadata(lock).unwrap().ino(), inode);
    assert_eq!(fs::metadata(&directory).unwrap().mode() & 0o777, 0o700);
    drop(next);
}

// T03 T37: no mkdir or chmod is allowed before the existing ancestor chain
// has passed the protected-path rule.
#[test]
fn bootstrap_refuses_unsafe_ancestors_before_creating_anything() {
    use capyctl_controller::ownership::CoordinatorStateLock;
    let root = state_dir();
    fs::set_permissions(root.path(), fs::Permissions::from_mode(0o770)).unwrap();
    assert!(CoordinatorStateLock::bootstrap(&root.path().join("absent/server")).is_err());
    assert!(!root.path().join("absent").exists());
    assert_eq!(fs::metadata(root.path()).unwrap().mode() & 0o777, 0o770);
}

// T04 T33: preparation is still ownership, but not yet a coordinator session.
// An early failure drops SQLite before releasing the lock and a retry starts
// the first session, not an extra recovery epoch.
#[test]
fn preparation_failure_keeps_ownership_until_its_connection_drops() {
    use capyctl_controller::ownership::CoordinatorStateLock;
    let root = state_dir();
    let preparing = CoordinatorStateLock::bootstrap(root.path())
        .unwrap()
        .open()
        .unwrap();
    assert!(CoordinatorStateLock::bootstrap(root.path()).is_err());
    let db = rusqlite::Connection::open(root.path().join("srv.sqlite3")).unwrap();
    assert_eq!(
        db.query_row("SELECT epoch FROM coordinator_session", [], |row| row
            .get::<_, i64>(0))
            .unwrap(),
        0
    );
    drop(db);
    drop(preparing);
    let owner = OwnedCoordinatorState::open(root.path()).unwrap();
    assert_eq!(owner.session().epoch(), 1);
}

// T04 T33: every role-owned extra connection extends the process guard,
// including when its original role/owner handle has already gone away.
#[test]
fn additional_connection_retains_ownership_through_sqlite_destruction() {
    use capyctl_controller::ownership::{CoordinatorStateLock, OwnedStoreConnection};
    let root = state_dir();
    let owner = std::sync::Arc::new(std::sync::Mutex::new(
        OwnedCoordinatorState::open(root.path()).unwrap(),
    ));
    let connection = OwnedStoreConnection::open(owner.clone()).unwrap();
    drop(owner);
    assert_eq!(connection.deployment_count().unwrap(), 0);
    assert!(CoordinatorStateLock::bootstrap(root.path()).is_err());
    drop(connection);
    assert!(CoordinatorStateLock::bootstrap(root.path()).is_ok());
}
