//! Embedded transactional SQLite store (ADR 0002): forward-only
//! migrations, transactional deployment acceptance with derived
//! idempotency, and owner-only file permissions.

pub mod attempts;
// ADR 0014 §7 (WE3): recorded checkpoint digests.
pub mod checkpoint_digests;
pub mod deployments;
pub mod desktop_grants;
pub mod development_controls;
pub mod dispatch;
pub mod enrollment;
// ADR 0037 §7: each launch's engine tracing decision, for the lane and status.
pub mod engine_tracing;
// ADR 0044 §§4–5: separate installer owners and authoritative uninstall usage.
pub mod engine_install;
pub mod events;
// ADR 0028 §5, §11: multi-node group plans, member owners and settlement.
pub mod groups;
pub mod host_drain;
pub mod host_publication;
pub mod host_versions;
pub mod inference_keys;
// ADR 0013 §5: deployment instances.
pub mod instances;
pub mod lifecycle;
// ADR 0014 amendment A1: default Initialize and Stop windows.
pub mod lifecycle_windows;
pub mod managed_configuration;
pub mod migrations;
// ADR 0008: declared remote model sources, materialized per host.
pub mod model_sources;
pub mod ordinary_lifecycle;
// ADR 0018 §4: durable profile retirements excluded from placement.
pub mod profile_retirement;
pub mod request_lease_cancellations;
pub mod residency;
pub mod resource_ledger;
// ADR 0007: resident floors attributed by process identity.
mod resident_floors;
mod resource_namespace;
pub mod resource_policy;
pub mod schema;
pub mod secrets;
// ADR 0013 §10 (I3): the router's read of serving instances.
pub mod serving;
pub mod snapshot;
// W10 gaps: dispatch closure reasons, switch in progress, warm residency.
pub mod switch_state;
// ADR 0040 §§4, 5, 7: browser sessions and one-time sign-in links.
pub mod ui_sessions;
// ADR 0053 §6: private bounded disk staging for completed video artifacts.
pub mod video_artifacts;
// ADR 0053 §§5–7: durable video generation jobs and quota reservations.
pub mod video_jobs;
// Owner decision 2026-10-09: single-launch wake canary references.
pub mod wake_canary;
// SPEC §6.3 (W6): `delete deployment` after verified cleanup, leaving a tombstone.
pub mod delete;

use std::fs;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use rusqlite::Connection;

pub use deployments::{
    AcceptDeployment, Accepted, DeploymentRow, GenerationRow, NewOperation, OpState, OperationRow,
    ReservationRow,
};

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("conflict: the request clashes with existing store state")]
    Conflict,
    #[error("idempotency conflict: same key with different content")]
    IdempotencyConflict,
    #[error("stale generation")]
    StaleGeneration,
    /// SPEC §13.2 / T33: the store was migrated by a newer keystone. An older
    /// binary never opens it, because it would read and write a schema it does
    /// not know.
    #[error(
        "the state store has schema version {found}, newer than the {supported} this keystone \
         supports; it was written by a newer keystone. Run that newer keystone, or restore the \
         store from a backup taken before the upgrade. The store was not modified"
    )]
    FromNewerVersion { found: i64, supported: i64 },
    /// A known stamp does not match that migration's released schema.
    #[error(
        "the state store at schema version {found} {reason}. \
         No migrations were applied. Back up the store and, only after verified cleanup \
         of all owned engines, recreate it with this keystone; do not edit its version stamps"
    )]
    IncompatiblePrereleaseSchema {
        found: i64,
        reason: migrations::IncompatibleLineage,
    },
    #[error(transparent)]
    Sql(#[from] rusqlite::Error),
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

/// How the request ledger's commits reach the disk (SPEC §10, owner decision
/// 2026-10-18). Every other write is always `synchronous=FULL`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RequestLedgerSync {
    /// Each lease grant and close is flushed to disk before it is reported
    /// written. Required whenever an engine can outlive this machine's OS.
    Full,
    /// Lease grants and closes are committed with `synchronous=NORMAL`: a
    /// process crash loses none of them, but an OS crash or power loss can
    /// lose the last ones. Only for a store whose every engine runs on this
    /// machine (standalone), so whatever loses a lease write also ends the
    /// engine work it accounts for, and no request runs unaccounted.
    LocalEnginesOnly,
}

/// File-backed or in-memory (for tests) durable store.
pub struct Store {
    pub(crate) conn: Connection,
    // Spec §3: the identity key that seals engine keys at rest. Absent until the
    // caller installs one with `set_secrets_key`; engine-key reads and writes fail
    // closed (`StoreError::Conflict`) until then.
    pub(crate) secrets: Option<secrets::SecretsKey>,
    pub(crate) request_ledger_sync: RequestLedgerSync,
}

impl Store {
    /// Opens (creating if needed) a file-backed store, applies missing
    /// migrations, and enforces owner-only permissions on the store
    /// file, its WAL/journal sidecars, and the containing directory.
    pub fn open(path: &Path) -> Result<Store, StoreError> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                // SPEC §13.3: missing private-state ancestors are private from creation.
                fs::DirBuilder::new()
                    .recursive(true)
                    .mode(0o700)
                    .create(parent)?;
                fs::set_permissions(parent, fs::Permissions::from_mode(0o700))?;
            }
        }
        // SPEC §13.3: SQLite and its sidecars inherit an owner-only database
        // from the first open, even under a permissive umask. Existing files
        // retain the handling below; never truncate or replace their contents.
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)
        {
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error.into()),
        }
        let conn = Connection::open(path)?;
        set_pragmas(&conn)?;
        migrations::apply(&conn)?;
        set_owner_only(path)?;
        Ok(Store {
            conn,
            secrets: None,
            request_ledger_sync: RequestLedgerSync::Full,
        })
    }

    /// In-memory store with the same schema and pragmas.
    pub fn open_in_memory() -> Result<Store, StoreError> {
        let conn = Connection::open_in_memory()?;
        set_pragmas(&conn)?;
        migrations::apply(&conn)?;
        Ok(Store {
            conn,
            secrets: None,
            request_ledger_sync: RequestLedgerSync::Full,
        })
    }

    /// SPEC §10 (owner decision 2026-10-18): relax the request ledger's
    /// commits on a store whose engines all run on this machine. A store opens
    /// with [`RequestLedgerSync::Full`].
    pub fn set_request_ledger_sync(&mut self, sync: RequestLedgerSync) {
        self.request_ledger_sync = sync;
    }

    /// How this store commits its request ledger (SPEC §10).
    pub fn request_ledger_sync(&self) -> RequestLedgerSync {
        self.request_ledger_sync
    }
}

/// SPEC §17 (bounded work per request): the router reads the store several
/// times per request and the request ledger writes it twice. Those statements
/// are prepared once per connection and reused (`prepare_cached`); the cache
/// holds them all with room for the coordinator's own cached statements, so
/// they do not evict each other. A cached statement is reset after each use
/// and re-prepared by SQLite after a schema change, so its results are those
/// of a freshly prepared one.
const STATEMENT_CACHE_CAPACITY: usize = 64;

fn set_pragmas(conn: &Connection) -> Result<(), StoreError> {
    conn.pragma_update(None, "journal_mode", "WAL")?;
    // SPEC §6.4, §10: every commit is on disk before it is reported written,
    // stated here rather than left to the SQLite build's WAL default.
    conn.pragma_update(None, "synchronous", "FULL")?;
    conn.pragma_update(None, "foreign_keys", "ON")?;
    conn.set_prepared_statement_cache_capacity(STATEMENT_CACHE_CAPACITY);
    Ok(())
}

fn set_owner_only(path: &Path) -> Result<(), StoreError> {
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    for suffix in ["-wal", "-shm", "-journal"] {
        let sidecar = PathBuf::from(format!("{}{suffix}", path.display()));
        if sidecar.exists() {
            fs::set_permissions(&sidecar, fs::Permissions::from_mode(0o600))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    // T37 — SPEC §13.3: private state is created privately under umask 000.
    // Isolate the process-wide umask from every other test in this binary.
    #[test]
    fn private_state_creation_under_permissive_umask() {
        const CHILD: &str = "KEYSTONE_STORE_PRIVATE_UMASK_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let output = std::process::Command::new("sh")
                .arg("-c")
                .arg("umask 000; exec \"$@\"")
                .arg("sh")
                .arg(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "tests::private_state_creation_under_permissive_umask",
                    "--nocapture",
                ])
                .env(CHILD, "1")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(
                stdout.contains("\nrunning 1 test\n")
                    && stdout.contains("test result: ok. 1 passed;"),
                "{stdout}"
            );
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
        let parent = dir.path().join("state/nested");
        let path = parent.join("srv.sqlite3");
        let store = Store::open(&path).unwrap();
        assert_eq!(mode(&dir.path().join("state")), 0o700);
        assert_eq!(mode(&parent), 0o700);
        assert_eq!(mode(&path), 0o600);
        for suffix in ["-wal", "-shm"] {
            assert_eq!(
                mode(&PathBuf::from(format!("{}{suffix}", path.display()))),
                0o600
            );
        }
        drop(store);
        fs::set_permissions(&parent, fs::Permissions::from_mode(0o777)).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o666)).unwrap();
        drop(Store::open(&path).unwrap());
        assert_eq!(mode(&parent), 0o700);
        assert_eq!(mode(&path), 0o600);

        let identity = dir.path().join("credentials/identity");
        let key_path = identity.join("secrets.key");
        let key = secrets::SecretsKey::load_or_create(&key_path).unwrap();
        assert_eq!(mode(&dir.path().join("credentials")), 0o700);
        assert_eq!(mode(&identity), 0o700);
        assert_eq!(mode(&key_path), 0o600);
        fs::set_permissions(&identity, fs::Permissions::from_mode(0o777)).unwrap();
        let same = secrets::SecretsKey::load_or_create(&key_path).unwrap();
        assert_eq!(same.fingerprint(), key.fingerprint());
        // Reading an existing key has never changed its containing directory.
        assert_eq!(mode(&identity), 0o777);
        let next_path = identity.join("next.key");
        secrets::SecretsKey::load_or_create(&next_path).unwrap();
        assert_eq!(mode(&identity), 0o700);
        assert_eq!(mode(&next_path), 0o600);
        fs::set_permissions(&key_path, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(secrets::SecretsKey::load_or_create(&key_path).is_err());
        assert_eq!(mode(&key_path), 0o644);
    }

    #[test]
    fn in_memory_store_is_migrated() {
        let s = Store::open_in_memory().unwrap();
        let version: i64 = s
            .conn
            .query_row("SELECT MAX(version) FROM schema_migrations", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(version as usize, migrations::MIGRATIONS.len());
        assert_eq!(s.deployment_count().unwrap(), 0);
    }

    #[test]
    fn wal_and_foreign_keys_are_enabled() {
        let dir = tempfile::tempdir().unwrap();
        let s = Store::open(&dir.path().join("srv.sqlite3")).unwrap();
        let mode: String = s
            .conn
            .query_row("PRAGMA journal_mode", [], |r| r.get(0))
            .unwrap();
        assert_eq!(mode, "wal");
        let fk: i64 = s
            .conn
            .query_row("PRAGMA foreign_keys", [], |r| r.get(0))
            .unwrap();
        assert_eq!(fk, 1);
    }

    // T33: a store migrated by a newer keystone is refused by an older binary, and
    // the refusal writes nothing, so the newer binary can still open it.
    #[test]
    fn store_from_a_newer_version_is_refused_and_left_unmodified() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("srv.sqlite3");
        let latest = migrations::latest_version();
        {
            let s = Store::open(&path).unwrap();
            // What a newer binary leaves behind: its own stamp and a table this
            // binary has never heard of.
            s.conn
                .execute_batch("CREATE TABLE from_the_future(x INTEGER);")
                .unwrap();
            s.conn
                .execute(
                    "INSERT INTO schema_migrations(version) VALUES (?1)",
                    [latest + 1],
                )
                .unwrap();
        }
        match Store::open(&path) {
            Err(StoreError::FromNewerVersion { found, supported }) => {
                assert_eq!((found, supported), (latest + 1, latest));
            }
            Err(other) => panic!("expected FromNewerVersion, got {other}"),
            Ok(_) => panic!("an older binary opened a newer store"),
        }
        let message = StoreError::FromNewerVersion {
            found: latest + 1,
            supported: latest,
        }
        .to_string();
        assert!(message.contains("newer keystone"), "{message}");
        assert!(message.contains("backup"), "{message}");
        let conn = Connection::open(&path).unwrap();
        let (max, stamps): (i64, i64) = conn
            .query_row(
                "SELECT MAX(version), COUNT(*) FROM schema_migrations",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!((max, stamps), (latest + 1, latest + 1));
        let future: i64 = conn
            .query_row(
                "SELECT count(*) FROM sqlite_master WHERE name='from_the_future'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(future, 1);
    }

    // T33: the store at exactly this binary's version reopens normally.
    #[test]
    fn store_at_the_latest_version_reopens() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("srv.sqlite3");
        drop(Store::open(&path).unwrap());
        drop(Store::open(&path).unwrap());
    }

    #[test]
    fn sidecars_are_owner_only() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("srv.sqlite3");
        let s = Store::open(&path).unwrap();
        s.conn.execute_batch("PRAGMA wal_checkpoint;").unwrap();
        let s2 = Store::open(&path).unwrap();
        drop(s2);
        drop(s);
        for sidecar in [
            format!("{}-wal", path.display()),
            format!("{}-shm", path.display()),
        ] {
            if let Ok(meta) = fs::metadata(&sidecar) {
                assert_eq!(meta.permissions().mode() & 0o077, 0, "{sidecar}");
            }
        }
    }
}
