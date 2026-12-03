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
            // A directory at the database path is a genuine store fault, not an
            // ownership refusal; every other unsafe leaf fails before SQLite.
            let opened = OwnedCoordinatorState::open(dir.path());
            if (name, kind) == ("srv.sqlite3", "directory") {
                assert!(
                    matches!(opened, Err(capyctl_controller::OwnedStateError::Store(_))),
                    "{name}/{kind} is a store fault"
                );
            } else {
                assert!(
                    matches!(
                        opened,
                        Err(capyctl_controller::OwnedStateError::Ownership(_))
                    ),
                    "{name}/{kind} must fail before opening SQLite"
                );
            }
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

fn mode(path: &Path) -> u32 {
    fs::symlink_metadata(path).unwrap().mode() & 0o7777
}

fn set_mode(path: &Path, mode: u32) {
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}

fn create_private_directory(path: &Path) {
    use std::os::unix::fs::DirBuilderExt;
    fs::DirBuilder::new().mode(0o700).create(path).unwrap();
}

/// A standalone-shaped layout, `<tmp>/state` as the root and its `server`
/// directory with a created, migrated and closed store.
fn primed_standalone() -> (tempfile::TempDir, std::path::PathBuf, std::path::PathBuf) {
    use capyctl_controller::ownership::CoordinatorStateLock;
    let tmp = state_dir();
    let root = tmp.path().join("state");
    create_private_directory(&root);
    let server = root.join("server");
    drop(
        CoordinatorStateLock::bootstrap_with_root(&server, &root)
            .unwrap()
            .open()
            .unwrap(),
    );
    (tmp, root, server)
}

fn leaf_at(server: &Path, name: &str, mode_bits: u32) {
    let path = server.join(name);
    if !path.exists() {
        fs::write(&path, b"").unwrap();
    }
    set_mode(&path, mode_bits);
}

// T02 T04 T33 (SPEC §13.2, 0.2.0 parity): every permission 0.2.0 repaired on a
// start is repaired again, but only once the controller lock is held.
#[test]
fn standalone_start_repairs_root_server_and_database_modes_under_the_guard() {
    use capyctl_controller::ownership::CoordinatorStateLock;
    for case in [
        "root_group_writable",
        "root_0755",
        "server_0755",
        "server_0777",
        "database_0644",
        "sidecars_0644",
        "first_run_root",
    ] {
        let (tmp, root, server) = if case == "first_run_root" {
            let tmp = state_dir();
            let root = tmp.path().join("state");
            create_private_directory(&root);
            let server = root.join("server");
            (tmp, root, server)
        } else {
            primed_standalone()
        };
        match case {
            "root_group_writable" | "first_run_root" => set_mode(&root, 0o775),
            "root_0755" => set_mode(&root, 0o755),
            "server_0755" => set_mode(&server, 0o755),
            "server_0777" => set_mode(&server, 0o777),
            "database_0644" => leaf_at(&server, "srv.sqlite3", 0o644),
            _ => {
                leaf_at(&server, "srv.sqlite3-wal", 0o644);
                leaf_at(&server, "srv.sqlite3-shm", 0o644);
            }
        }
        let guard = CoordinatorStateLock::bootstrap_with_root(&server, &root)
            .unwrap_or_else(|error| panic!("{case}: {error}"));
        assert_eq!(mode(&root), 0o700, "{case}");
        assert_eq!(mode(&server), 0o700, "{case}");
        for name in ["srv.sqlite3", "srv.sqlite3-wal", "srv.sqlite3-shm"] {
            if server.join(name).exists() {
                assert_eq!(mode(&server.join(name)), 0o600, "{case}/{name}");
            }
        }
        guard
            .open()
            .unwrap_or_else(|error| panic!("{case}: {error}"));
        drop(tmp);
    }
}

// T02 T04 T33: a crash during the first store open leaves SQLite's own files
// at the umask's 0644, which the next start repairs under its guard instead
// of refusing until someone runs chmod.
#[test]
fn first_open_crash_leaves_are_repaired_and_the_store_opens() {
    use capyctl_controller::ownership::CoordinatorStateLock;
    for shape in ["empty_database", "migrated_database"] {
        let (tmp, root, server) = primed_standalone();
        if shape == "empty_database" {
            fs::remove_file(server.join("srv.sqlite3")).unwrap();
        }
        for name in ["srv.sqlite3", "srv.sqlite3-wal", "srv.sqlite3-shm"] {
            leaf_at(&server, name, 0o644);
        }
        let guard = CoordinatorStateLock::bootstrap_with_root(&server, &root)
            .unwrap_or_else(|error| panic!("{shape}: {error}"));
        for name in ["srv.sqlite3", "srv.sqlite3-wal", "srv.sqlite3-shm"] {
            assert_eq!(mode(&server.join(name)), 0o600, "{shape}/{name}");
        }
        let owned = guard
            .open()
            .unwrap()
            .begin_session(capyctl_store::secrets::SecretsKey::generate_ephemeral())
            .unwrap();
        assert_eq!(owned.session().epoch(), 1, "{shape}");
        drop(owned);
        drop(tmp);
    }
}

// T02 T04 T33: a start that loses the lock repairs and writes nothing, and the
// winner's persistent lock inode is reused by the next owner.
#[test]
fn losing_start_leaves_repairable_modes_untouched_and_the_lock_inode_is_reused() {
    use capyctl_controller::ownership::CoordinatorStateLock;
    let (_tmp, root, server) = primed_standalone();
    let owner = CoordinatorStateLock::bootstrap_with_root(&server, &root).unwrap();
    let lock = server.join("controller.lock");
    let inode = fs::metadata(&lock).unwrap().ino();
    set_mode(&root, 0o777);
    set_mode(&server, 0o755);
    leaf_at(&server, "srv.sqlite3", 0o644);
    leaf_at(&server, "srv.sqlite3-wal", 0o644);
    leaf_at(&server, "srv.sqlite3-shm", 0o644);
    let paths = [
        root.clone(),
        server.clone(),
        server.join("srv.sqlite3"),
        server.join("srv.sqlite3-wal"),
        server.join("srv.sqlite3-shm"),
        lock.clone(),
    ];
    let before: Vec<u32> = paths.iter().map(|path| mode(path)).collect();
    let names_before = fs::read_dir(&server).unwrap().count();
    match CoordinatorStateLock::bootstrap_with_root(&server, &root)
        .err()
        .expect("the loser is refused")
    {
        capyctl_controller::OwnedStateError::Ownership(error) => {
            assert_eq!(error.kind(), std::io::ErrorKind::WouldBlock, "{error}");
        }
        other => panic!("unexpected refusal: {other}"),
    }
    let after: Vec<u32> = paths.iter().map(|path| mode(path)).collect();
    assert_eq!(after, before);
    assert_eq!(fs::read_dir(&server).unwrap().count(), names_before);
    assert_eq!(fs::metadata(&lock).unwrap().ino(), inode);
    drop(owner);
    let next = CoordinatorStateLock::bootstrap_with_root(&server, &root).unwrap();
    assert_eq!(fs::metadata(&lock).unwrap().ino(), inode);
    assert_eq!(mode(&root), 0o700);
    assert_eq!(mode(&server), 0o700);
    drop(next);
}

// T03 T37: only the state root and what is below it are repairable; a shared
// ancestor above it, or a root that does not contain the state directory, is
// refused before anything is created or changed.
#[test]
fn protected_ancestors_above_the_repairable_root_are_refused_without_writes() {
    use capyctl_controller::ownership::CoordinatorStateLock;
    let tmp = state_dir();
    let root = tmp.path().join("state");
    create_private_directory(&root);
    set_mode(&root, 0o777);
    set_mode(tmp.path(), 0o770);
    assert!(CoordinatorStateLock::bootstrap_with_root(&root.join("server"), &root).is_err());
    assert!(!root.join("server").exists());
    assert_eq!(mode(&root), 0o777);
    assert_eq!(mode(tmp.path()), 0o770);
    set_mode(tmp.path(), 0o700);
    let elsewhere = tmp.path().join("elsewhere");
    assert!(CoordinatorStateLock::bootstrap_with_root(&root.join("server"), &elsewhere).is_err());
    assert!(!root.join("server").exists());
    assert_eq!(mode(&root), 0o777);
}

// T03 T37: the per-component symbolic-link rule holds on the bootstrap path,
// for a link above the state root and for a state root that is itself a link.
#[test]
fn symlinked_ancestor_is_refused_before_bootstrap_creates_anything() {
    use capyctl_controller::ownership::CoordinatorStateLock;
    let tmp = state_dir();
    let real = tmp.path().join("real");
    create_private_directory(&real);
    set_mode(&real, 0o700);
    let link = tmp.path().join("link");
    symlink(&real, &link).unwrap();
    assert!(CoordinatorStateLock::bootstrap(&link.join("absent/server")).is_err());
    let state = link.join("state");
    assert!(CoordinatorStateLock::bootstrap_with_root(&state.join("server"), &state).is_err());
    assert_eq!(fs::read_dir(&real).unwrap().count(), 0);

    let aliased = tmp.path().join("aliased");
    create_private_directory(&aliased);
    set_mode(&aliased, 0o755);
    let alias = tmp.path().join("alias");
    symlink(&aliased, &alias).unwrap();
    assert!(CoordinatorStateLock::bootstrap_with_root(&alias.join("server"), &alias).is_err());
    assert_eq!(fs::read_dir(&aliased).unwrap().count(), 0);
    assert_eq!(mode(&aliased), 0o755);
}

// T04 T33: a genuine SQLite fault keeps its Store variant (an internal error to
// the CLI), and the guard is released with the failed preparation.
#[test]
fn a_directory_at_the_database_path_is_a_store_fault_and_releases_the_guard() {
    use capyctl_controller::ownership::CoordinatorStateLock;
    let tmp = state_dir();
    let root = tmp.path().join("state");
    let server = root.join("server");
    let guard = CoordinatorStateLock::bootstrap_with_root(&server, &root).unwrap();
    create_private_directory(&server.join("srv.sqlite3"));
    assert!(matches!(
        guard.open().err().expect("a store fault"),
        capyctl_controller::OwnedStateError::Store(_)
    ));
    drop(CoordinatorStateLock::bootstrap_with_root(&server, &root).unwrap());
}

// T03 T37 / SPEC §13.2: unlike standalone, the server/direct bootstrap keeps
// 0.2.0's strict refusal and never repairs existing directories or SQLite files.
#[test]
fn server_bootstrap_remains_strict_for_existing_directory_and_database_modes() {
    use capyctl_controller::ownership::CoordinatorStateLock;
    for (name, loose_mode) in [("", 0o755), ("srv.sqlite3", 0o644)] {
        let (_tmp, _root, server) = primed_standalone();
        let path = if name.is_empty() {
            server.clone()
        } else {
            server.join(name)
        };
        let lock = server.join("controller.lock");
        let inode = fs::metadata(&lock).unwrap().ino();
        set_mode(&path, loose_mode);
        let result = CoordinatorStateLock::bootstrap(&server).and_then(|guard| guard.open());
        assert!(matches!(
            &result,
            Err(capyctl_controller::OwnedStateError::Ownership(error))
                if error.kind() == std::io::ErrorKind::PermissionDenied
        ));
        assert_eq!(mode(&path), loose_mode);
        assert_eq!(fs::metadata(&lock).unwrap().ino(), inode);
    }
}

// T02 T37 / SPEC §15.2: ROOT/ names the same first-run repair boundary as ROOT;
// only the already-normalized server path determines its borrowed spelling.
#[test]
fn first_run_accepts_a_trailing_slash_on_the_repairable_root() {
    use capyctl_controller::ownership::CoordinatorStateLock;
    let tmp = state_dir();
    let root = tmp.path().join("state");
    let server = root.join("server");
    let mut trailing = root.as_os_str().to_os_string();
    trailing.push("/");
    let guard = CoordinatorStateLock::bootstrap_with_root(&server, Path::new(&trailing)).unwrap();
    assert_eq!(mode(&root), 0o700);
    assert_eq!(mode(&server), 0o700);
    guard.open().unwrap();
}

// T03 T37 / SPEC §13.2: permissions that prevent reaching or creating the lock
// require operator repair, rather than any mode changes before flock.
// The refusal names the directory and tells its owner how to restore access.
#[test]
fn unsearchable_repairable_directory_is_refused_with_chmod_guidance() {
    use capyctl_controller::ownership::CoordinatorStateLock;
    for root_is_unsearchable in [true, false] {
        let (_tmp, root, server) = primed_standalone();
        let directory = if root_is_unsearchable { &root } else { &server };
        set_mode(directory, 0o600);
        let failure = CoordinatorStateLock::bootstrap_with_root(&server, &root)
            .err()
            .expect("unsearchable directories require operator repair");
        let text = failure.to_string();
        // Restore search so assertions and cleanup can inspect the children.
        let retained_mode = mode(directory);
        set_mode(directory, 0o700);
        assert_eq!(retained_mode, 0o600);
        assert!(text.contains(&directory.display().to_string()), "{text}");
        let quoted = directory.to_str().unwrap().replace('\'', "'\\''");
        assert!(text.contains(&format!("chmod u+x -- '{quoted}'")), "{text}");
        assert!(matches!(
            &failure,
            capyctl_controller::OwnedStateError::Ownership(error)
                if error.kind() == std::io::ErrorKind::PermissionDenied
        ));
    }
}

// T02 T04 T37 / SPEC §13.2: searchable directories and DB/WAL/SHM/journal
// leaves need no owner-read bit for permission repair under the held guard.
#[test]
fn unreadable_searchable_directories_and_unreadable_database_leaves_are_repaired() {
    use capyctl_controller::ownership::CoordinatorStateLock;
    for (directory_mode, leaf_mode) in [(0o300, 0o000), (0o100, 0o200)] {
        let (_tmp, root, server) = primed_standalone();
        for name in [
            "srv.sqlite3",
            "srv.sqlite3-wal",
            "srv.sqlite3-shm",
            "srv.sqlite3-journal",
        ] {
            leaf_at(&server, name, leaf_mode);
        }
        set_mode(&server, directory_mode);
        set_mode(&root, directory_mode);
        let attempt = CoordinatorStateLock::bootstrap_with_root(&server, &root);
        // Cleanup remains possible even if an assertion below catches failure.
        let root_mode = mode(&root);
        let server_mode = mode(&server);
        set_mode(&root, 0o700);
        set_mode(&server, 0o700);
        let guard = attempt.unwrap_or_else(|error| panic!("{directory_mode:o}: {error}"));
        assert_eq!(root_mode, 0o700);
        assert_eq!(server_mode, 0o700);
        for name in [
            "srv.sqlite3",
            "srv.sqlite3-wal",
            "srv.sqlite3-shm",
            "srv.sqlite3-journal",
        ] {
            assert_eq!(mode(&server.join(name)), 0o600, "{name}");
        }
        drop(guard);
    }
}

// T03 T37 / SPEC §13.2: an owner-unwritable directory is refused only when
// creating a missing child or controller.lock needs its write permission.
// Even paths containing shell metacharacters get an exact safely quoted fix.
#[test]
fn missing_child_or_lock_under_unwritable_directory_has_actionable_refusal() {
    use capyctl_controller::ownership::CoordinatorStateLock;
    for missing_child in [true, false] {
        let tmp = state_dir();
        let root = tmp.path().join("state's $directory");
        create_private_directory(&root);
        let server = root.join("server");
        let blocked = if missing_child {
            &root
        } else {
            create_private_directory(&server);
            &server
        };
        set_mode(blocked, 0o500);
        let result = CoordinatorStateLock::bootstrap_with_root(&server, &root);
        let retained_mode = mode(blocked);
        let child_exists = if missing_child {
            server.exists()
        } else {
            server.join("controller.lock").exists()
        };
        // Restore owner write for cleanup, not as part of startup.
        set_mode(blocked, 0o700);
        let failure = result.err().expect("creating the lock needs owner write");
        assert_eq!(retained_mode, 0o500);
        assert!(!child_exists);
        let text = failure.to_string();
        let quoted = blocked.to_str().unwrap().replace('\'', "'\\''");
        assert!(text.contains(&blocked.display().to_string()), "{text}");
        assert!(text.contains(&format!("chmod u+w -- '{quoted}'")), "{text}");
        assert!(matches!(
            &failure,
            capyctl_controller::OwnedStateError::Ownership(error)
                if error.kind() == std::io::ErrorKind::PermissionDenied
        ));
    }
}

// T02 T04 T37 / SPEC §13.2: an existing child does not need its parent's
// write permission, even when the child still needs its own lock created.
#[test]
fn unwritable_root_with_existing_writable_server_still_repairs_under_guard() {
    use capyctl_controller::ownership::CoordinatorStateLock;
    let tmp = state_dir();
    let root = tmp.path().join("state");
    let server = root.join("server");
    create_private_directory(&root);
    create_private_directory(&server);
    set_mode(&root, 0o100);
    let result = CoordinatorStateLock::bootstrap_with_root(&server, &root);
    let retained_mode = mode(&root);
    set_mode(&root, 0o700);
    let guard = result.unwrap_or_else(|error| panic!("the server is writable: {error}"));
    assert_eq!(retained_mode, 0o700);
    assert!(server.join("controller.lock").is_file());
    drop(guard);
}
