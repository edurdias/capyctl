//! Lock-before-session composition for a protected, service-owned state directory.

use keystone_launchers::ControllerLock;
use keystone_store::{
    dispatch::{CoordinatorSession, DispatchError},
    secrets::SecretsKey,
    Store, StoreError,
};
use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

/// Shared application ownership; guards must never cross an external await.
pub type SharedCoordinatorState = std::sync::Arc<std::sync::Mutex<OwnedCoordinatorState>>;

#[derive(Debug, thiserror::Error)]
pub enum OwnedStateError {
    #[error("controller state ownership failed: {0}")]
    Ownership(#[from] io::Error),
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error(transparent)]
    Session(#[from] DispatchError),
}

/// Startup ownership before configuration generation or the first SQLite open.
/// The same persistent lock inode is reused; dropping a guard never unlinks it.
pub struct CoordinatorStateLock {
    state_dir: PathBuf,
    _lock: ControllerLock,
}

impl CoordinatorStateLock {
    /// SPEC §13.2: server/direct callers require existing protected state,
    /// without repairing it. Only genuinely absent lock directories are made.
    pub fn bootstrap(state_dir: &Path) -> Result<Self, OwnedStateError> {
        validate_directory_name(state_dir)?;
        keystone_launchers::validate_controller_lock_path(&state_dir.join("controller.lock"))?;
        create_missing_directories(state_dir, fs::metadata("/proc/self")?.uid())?;
        Self::acquire(state_dir)
    }

    /// SPEC §§13.2, 15.2: take the controller lock for `state_dir`, which is
    /// `repairable_root` or lies below it (standalone: `ROOT/server` and
    /// `ROOT`).
    ///
    /// Until the flock is won this only reads, apart from creating the
    /// genuinely absent directories needed to hold `controller.lock`, made
    /// private at `mkdir` time. Ancestors above the root must already satisfy
    /// the protected-path rule and no component may be a symbolic link. The
    /// root and the directories below it may carry loose modes; they and the
    /// SQLite files are tightened only after the lock is won, as 0.2.0 did on
    /// every start: those directories to 0700 and the database, WAL, shared
    /// memory and journal files to 0600 (a crash during the first store open
    /// leaves them 0644 under a permissive umask). Directory permissions that
    /// prevent reaching or creating the lock require the operator to restore
    /// owner search/write first. A losing start therefore changes nothing.
    pub fn bootstrap_with_root(
        state_dir: &Path,
        repairable_root: &Path,
    ) -> Result<Self, OwnedStateError> {
        let uid = fs::metadata("/proc/self")?.uid();
        validate_directory_name(state_dir)?;
        // Match components against the already normalized state path: ROOT/
        // is the same repair boundary as ROOT, with no owned normalization.
        let repairable_root = state_dir
            .ancestors()
            .find(|ancestor| ancestor.components().eq(repairable_root.components()))
            .ok_or_else(|| unsafe_path(state_dir, "it is not inside its repairable state root"))?;
        let lock_path = state_dir.join("controller.lock");
        keystone_launchers::validate_controller_lock_path_with_repairable_root(
            &lock_path,
            repairable_root,
        )?;
        create_missing_directories(state_dir, uid)?;
        let lock = ControllerLock::acquire_with_repairable_root(&lock_path, repairable_root)?;
        let database_files = DATABASE_FILES.map(|name| state_dir.join(name));
        lock.repair_private_state(&lock_path, repairable_root, &database_files)?;
        validate_directory(state_dir, uid)?;
        Ok(Self {
            state_dir: state_dir.to_path_buf(),
            _lock: lock,
        })
    }

    /// Strict, repair-free acquisition for an already protected directory.
    fn acquire(state_dir: &Path) -> Result<Self, OwnedStateError> {
        let uid = fs::metadata("/proc/self")?.uid();
        validate_directory(state_dir, uid)?;
        let lock = ControllerLock::acquire(&state_dir.join("controller.lock"))?;
        // SPEC §13.2 / T03: server/direct acquisition retains its original
        // strict leaf refusals; standalone preparation uses bootstrap_with_root.
        for name in DATABASE_FILES {
            validate_database_file(&state_dir.join(name), uid)?;
        }
        Ok(Self {
            state_dir: state_dir.to_path_buf(),
            _lock: lock,
        })
    }

    /// Open and migrate once, still without advancing the coordinator session.
    /// A database path that is a directory is not refused here: opening it is a
    /// genuine store fault, reported as [`OwnedStateError::Store`].
    pub fn open(self) -> Result<LockedCoordinatorStore, OwnedStateError> {
        let uid = fs::metadata("/proc/self")?.uid();
        for name in DATABASE_FILES {
            let path = self.state_dir.join(name);
            let main_file_is_a_directory = name == DATABASE_FILES[0]
                && fs::symlink_metadata(&path).is_ok_and(|metadata| metadata.is_dir());
            if !main_file_is_a_directory {
                validate_database_file(&path, uid)?;
            }
        }
        let store = Store::open(&self.state_dir.join(DATABASE_FILES[0]))?;
        Ok(LockedCoordinatorStore { store, lock: self })
    }
}

/// The database and its sidecars, main file first.
const DATABASE_FILES: [&str; 4] = [
    "srv.sqlite3",
    "srv.sqlite3-wal",
    "srv.sqlite3-shm",
    "srv.sqlite3-journal",
];

fn create_missing_directories(state_dir: &Path, uid: u32) -> io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    let missing = missing_state_directories_with(state_dir, &|path| fs::symlink_metadata(path))?;
    for directory in missing {
        match fs::DirBuilder::new().mode(0o700).create(directory) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
        let created = fs::symlink_metadata(directory)?;
        if !created.is_dir() || created.uid() != uid {
            return Err(unsafe_path(directory, "not a directory owned by you"));
        }
    }
    Ok(())
}

/// Startup's parent-first creation plan, without creating anything.
pub fn missing_state_directories_with<'a>(
    state_dir: &'a Path,
    metadata_at: &impl Fn(&Path) -> io::Result<fs::Metadata>,
) -> io::Result<Vec<&'a Path>> {
    let mut missing = Vec::new();
    for ancestor in state_dir.ancestors() {
        match metadata_at(ancestor) {
            Ok(_) => break,
            Err(error) if error.kind() == io::ErrorKind::NotFound => missing.push(ancestor),
            Err(error) => return Err(error),
        }
    }
    missing.reverse();
    Ok(missing)
}

/// Preparation keeps the connection before its guard in drop order, including
/// every error before session creation (SPEC §13.2, ADR 0002).
pub struct LockedCoordinatorStore {
    store: Store,
    lock: CoordinatorStateLock,
}

impl LockedCoordinatorStore {
    pub fn store(&self) -> &Store {
        &self.store
    }

    pub fn begin_session(
        mut self,
        secrets: SecretsKey,
    ) -> Result<OwnedCoordinatorState, OwnedStateError> {
        self.store.set_secrets_key(secrets);
        let session = self.store.begin_coordinator_session()?;
        Ok(OwnedCoordinatorState {
            store: self.store,
            session,
            worker_claimed: false,
            observations: Default::default(),
            _lock: self.lock,
        })
    }
}

/// A role's additional observation or browser-session connection. Keeping it
/// alive also keeps the primary owner alive; SQLite always drops first.
pub struct OwnedStoreConnection {
    store: Store,
    _owner: SharedCoordinatorState,
}

impl OwnedStoreConnection {
    pub fn open(owner: SharedCoordinatorState) -> Result<Self, OwnedStateError> {
        let store = {
            let owned = owner
                .lock()
                .map_err(|_| io::Error::other("ownership mutex poisoned"))?;
            Store::open(&owned._lock.state_dir.join("srv.sqlite3"))?
        };
        Ok(Self {
            store,
            _owner: owner,
        })
    }
}

impl std::ops::Deref for OwnedStoreConnection {
    type Target = Store;

    fn deref(&self) -> &Store {
        &self.store
    }
}

/// One store/session pair whose process lock outlives its SQLite connection.
/// Fields are private, non-extractable, and drop in declaration order.
pub struct OwnedCoordinatorState {
    store: Store,
    session: CoordinatorSession,
    worker_claimed: bool,
    observations: std::sync::Arc<crate::observation_cache::ObservationCache>,
    _lock: CoordinatorStateLock,
}

impl OwnedCoordinatorState {
    /// For tests only: opens the state directory under an identity key that is
    /// generated here and dies with the process. Nothing it seals can be opened
    /// again after a restart, so a store opened this way could hold engine keys
    /// that S1r can never recover. Product startup instead acquires a
    /// `CoordinatorStateLock` and supplies the durable identity key to
    /// `LockedCoordinatorStore::begin_session`.
    ///
    /// The directory must already exist, be canonical, service-owned and 0700.
    /// Existing SQLite files must be service-owned, single-link regular 0600
    /// files. No repair is attempted. Root and the service UID are trusted not
    /// to replace paths concurrently; this is not a sandbox against that UID.
    /// This constructor establishes ownership, not runtime reconciliation.
    #[doc(hidden)]
    pub fn open(state_dir: &Path) -> Result<Self, OwnedStateError> {
        // Spec §3: a store with no identity key cannot seal an engine key, and a
        // caller that never launches an engine still needs one installed rather
        // than a store that fails the first time it is asked. An ephemeral key
        // lives only for this process, so nothing it seals survives a restart;
        // product startup supplies the durable identity key instead.
        CoordinatorStateLock::acquire(state_dir)?
            .open()?
            .begin_session(SecretsKey::generate_ephemeral())
    }

    /// SPEC §10 (owner decision 2026-10-18): a standalone role, whose engines
    /// all run on this machine, commits its request ledger with
    /// `synchronous=NORMAL` ([`keystone_store::RequestLedgerSync`]). A server
    /// with remote hosts never calls this: an engine on a surviving host
    /// would run a request whose lease a power loss here had erased.
    pub fn with_local_engines_only(mut self) -> Self {
        self.store
            .set_request_ledger_sync(keystone_store::RequestLedgerSync::LocalEnginesOnly);
        self
    }

    pub fn store(&self) -> &Store {
        &self.store
    }
    pub fn session(&self) -> &CoordinatorSession {
        &self.session
    }

    /// ADR 0046 P3: reading the cache never invokes its observation source.
    pub fn observations(&self) -> std::sync::Arc<crate::observation_cache::ObservationCache> {
        self.observations.clone()
    }

    /// One worker for this session, including after it conservatively halts.
    pub(crate) fn claim_worker(&mut self) -> bool {
        if self.worker_claimed {
            return false;
        }
        self.worker_claimed = true;
        true
    }

    /// Tests only: a controller restart on this store. A new coordinator
    /// session begins (the old one is retired, as after a crash) and a new
    /// worker may claim it.
    #[cfg(test)]
    pub(crate) fn restart_session(&mut self) -> Result<(), OwnedStateError> {
        self.session = self.store.begin_coordinator_session()?;
        self.worker_claimed = false;
        Ok(())
    }
}

/// Found live 2026-10-03: the refusal names the path and the rule it breaks.
fn unsafe_path(at: &Path, why: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        format!("unsafe controller state path {}: {why}", at.display()),
    )
}

/// SPEC §13.3: validate the name even when inspection must not create it.
pub fn validate_directory_name(path: &Path) -> io::Result<()> {
    let text = path
        .to_str()
        .ok_or_else(|| unsafe_path(path, "the path is not valid UTF-8"))?;
    if !text.starts_with('/')
        || text.len() > 4000
        || text.chars().any(char::is_control)
        || text[1..]
            .split('/')
            .any(|part| matches!(part, "" | "." | ".."))
    {
        return Err(unsafe_path(
            path,
            "the path must be absolute and normalized",
        ));
    }
    Ok(())
}

fn validate_directory(path: &Path, uid: u32) -> io::Result<()> {
    validate_directory_name(path)?;
    let metadata = fs::symlink_metadata(path)?;
    validate_directory_metadata(path, uid, &metadata, metadata.mode() & 0o7777)?;
    if path.canonicalize()? != path {
        return Err(unsafe_path(
            path,
            "it is reached through a symbolic link; name its real path",
        ));
    }
    // ControllerLock checks every ancestor before creating the lock.
    Ok(())
}

/// Startup's directory predicate, applied to actual or explicitly planned mode.
/// A planned mode must come from the guarded startup permission-repair decision.
pub fn validate_directory_metadata(
    path: &Path,
    uid: u32,
    metadata: &fs::Metadata,
    effective_mode: u32,
) -> io::Result<()> {
    if !metadata.is_dir() || metadata.uid() != uid {
        return Err(unsafe_path(path, "not a directory owned by you"));
    }
    if effective_mode != 0o700 {
        return Err(unsafe_path(
            path,
            &format!("its mode is {effective_mode:o}; keystone's state directory must be 0700",),
        ));
    }
    Ok(())
}

/// The startup SQLite leaf rule; a missing leaf is allowed, never created.
fn validate_database_file(path: &Path, uid: u32) -> io::Result<()> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    validate_database_metadata(path, uid, &metadata, metadata.mode() & 0o7777)
}

/// Startup's SQLite predicate, using an actual or planned permission mode.
/// Planning never relaxes owner, type or hard-link checks.
pub fn validate_database_metadata(
    path: &Path,
    uid: u32,
    metadata: &fs::Metadata,
    effective_mode: u32,
) -> io::Result<()> {
    if !metadata.is_file()
        || metadata.nlink() != 1
        || metadata.uid() != uid
        || effective_mode != 0o600
    {
        return Err(unsafe_path(
            path,
            "not a single-link regular file owned by you with mode 0600",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn planned_modes_use_the_same_strict_startup_predicate() {
        let root = tempfile::tempdir().unwrap();
        fs::set_permissions(root.path(), fs::Permissions::from_mode(0o755)).unwrap();
        let directory = fs::symlink_metadata(root.path()).unwrap();
        let uid = directory.uid();
        let path = Path::new("/home/me/state");
        assert!(validate_directory_metadata(path, uid, &directory, 0o755).is_err());
        let mode = keystone_launchers::directory_permission_repair(path, &directory, uid)
            .unwrap()
            .unwrap();
        assert!(validate_directory_metadata(path, uid, &directory, mode).is_ok());
        assert!(validate_directory_metadata(path, uid.wrapping_add(1), &directory, mode).is_err());

        let database = root.path().join("state.db");
        fs::write(&database, []).unwrap();
        fs::set_permissions(&database, fs::Permissions::from_mode(0o644)).unwrap();
        let metadata = fs::symlink_metadata(&database).unwrap();
        assert!(validate_database_metadata(path, uid, &metadata, 0o644).is_err());
        let mode = keystone_launchers::database_permission_repair(&metadata, uid).unwrap();
        assert!(validate_database_metadata(path, uid, &metadata, mode).is_ok());
        assert!(validate_database_metadata(path, uid, &directory, mode).is_err());
        fs::hard_link(&database, root.path().join("alias.db")).unwrap();
        let linked = fs::symlink_metadata(&database).unwrap();
        assert!(keystone_launchers::database_permission_repair(&linked, uid).is_none());
        assert!(validate_database_metadata(path, uid, &linked, mode).is_err());
    }
}
