//! Forward-only migrations, versioned in `schema_migrations`.

use rusqlite::{Connection, OptionalExtension};

use crate::StoreError;

use crate::schema::{
    SCHEMA_V1, SCHEMA_V10, SCHEMA_V11, SCHEMA_V12, SCHEMA_V13, SCHEMA_V14, SCHEMA_V15, SCHEMA_V16,
    SCHEMA_V17, SCHEMA_V18, SCHEMA_V19, SCHEMA_V2, SCHEMA_V20, SCHEMA_V21, SCHEMA_V22, SCHEMA_V23,
    SCHEMA_V24, SCHEMA_V25, SCHEMA_V26, SCHEMA_V27, SCHEMA_V28, SCHEMA_V29, SCHEMA_V3, SCHEMA_V30,
    SCHEMA_V31, SCHEMA_V32, SCHEMA_V33, SCHEMA_V34, SCHEMA_V35, SCHEMA_V36, SCHEMA_V37, SCHEMA_V38,
    SCHEMA_V39, SCHEMA_V4, SCHEMA_V40, SCHEMA_V41, SCHEMA_V42, SCHEMA_V43, SCHEMA_V44, SCHEMA_V45,
    SCHEMA_V46, SCHEMA_V47, SCHEMA_V48, SCHEMA_V49, SCHEMA_V5, SCHEMA_V50, SCHEMA_V51, SCHEMA_V52,
    SCHEMA_V53, SCHEMA_V54, SCHEMA_V55, SCHEMA_V56, SCHEMA_V57, SCHEMA_V58, SCHEMA_V59, SCHEMA_V6,
    SCHEMA_V60, SCHEMA_V61, SCHEMA_V62, SCHEMA_V63, SCHEMA_V64, SCHEMA_V67, SCHEMA_V7, SCHEMA_V8,
    SCHEMA_V9,
};

/// One entry per version; `MIGRATIONS[0]` is version 1. Not formatted by
/// rustfmt, which moves a comment onto the previous entry's line.
#[rustfmt::skip]
pub const MIGRATIONS: &[&str] = &[
    SCHEMA_V1, SCHEMA_V2, SCHEMA_V3, SCHEMA_V4, SCHEMA_V5, SCHEMA_V6, SCHEMA_V7, SCHEMA_V8,
    SCHEMA_V9, SCHEMA_V10, SCHEMA_V11, SCHEMA_V12, SCHEMA_V13, SCHEMA_V14, SCHEMA_V15, SCHEMA_V16,
    SCHEMA_V17, SCHEMA_V18, SCHEMA_V19,
    // ADR 0014 §7 (WE3): recorded checkpoint digests.
    SCHEMA_V20, // SPEC §3: endpoint port leases keyed per host.
    SCHEMA_V21, // ADR 0013 §5: deployment instances.
    SCHEMA_V22,
    // ADR 0013 §4, §6, §7 (I2): the instance is the unit of runtime.
    SCHEMA_V23, // SPEC §4.3, owner decision 4: durable host drain markers.
    SCHEMA_V24, // SPEC §§3.1, 7.3: hosts advertising per-launch journal claims.
    SCHEMA_V25, // ADR 0013 §4 (P1): hosts advertising per-instance fencing.
    SCHEMA_V26, // Owner decision 2026-09-23: measured startup peaks.
    SCHEMA_V27,
    // W10 gaps: dispatch closure reasons, switches in progress, warm residency.
    SCHEMA_V28,
    // Owner decision 2026-09-23: checkpoint weights sized before the digest.
    SCHEMA_V29,
    // SPEC §4.3 (router review item 14): drain intents written before any Stop.
    SCHEMA_V30,
    // SPEC §4.3: drain intent deadlines, so an abandoned intent expires.
    SCHEMA_V31,
    // ADR 0016: host recovery invitations and per-certificate revocation.
    SCHEMA_V32,
    // ADR 0008: materialization state of declared remote model sources.
    SCHEMA_V33,
    // ADR 0017: each host's declared version, capabilities and skew verdict.
    SCHEMA_V34,
    // ADR 0018 §4: durable profile retirements and their stops.
    SCHEMA_V35,
    // ADR 0018 §4, §5: the profiles standalone's embedded host publishes.
    SCHEMA_V36,
    // ADR 0019: per-GPU resolutions and each instance's placed GPU.
    SCHEMA_V37,
    // SPEC §10 (2026-10-01): cancellations of hung-up requests.
    SCHEMA_V38,
    // ADR 0014 amendment A13: measured parked residue per revision.
    SCHEMA_V39,
    // ADR 0014 amendment A16: the hybrid state slot beside the weights.
    SCHEMA_V40,
    // ADR 0028 §5, §6: multi-node group plans and per-host digests.
    SCHEMA_V41,
    // ADR 0028 §8, §11: member Launch handles and the failed rank.
    SCHEMA_V42,
    // ADR 0028 §12: wake canary references and group failure codes.
    SCHEMA_V43,
    // ADR 0014 amendment A19: each launch's first and latest parked residue.
    SCHEMA_V44,
    // SPEC §6.5, §10: explicit activation, per revision and per host.
    SCHEMA_V45,
    // ADR 0014 §7 (amendment of 2026-10-08): checkpoint digest provenance.
    SCHEMA_V46,
    // ADR 0008 amendment 2026-10-08: one source row per key (a drafter's too).
    SCHEMA_V47,
    // Owner decision 2026-10-09: each single launch's wake canary reference.
    SCHEMA_V48,
    // ADR 0030 §4: wake canary probe kind and version, and decision references.
    SCHEMA_V49,
    // SPEC §17 (owner decision 2026-10-18): history indexes for the router's
    // serving-instance read.
    SCHEMA_V50,
    // SPEC §10 (amended 2026-10-21): whether the engine answered a cancelled
    // request; old rows read as not answered.
    SCHEMA_V51,
    // ADR 0019 §3: startup peaks per memory domain (a discrete GPU's card and
    // host RAM apart).
    SCHEMA_V52,
    // ADR 0033: per-launch LMCache plans, sticky fallbacks, measured
    // overheads and relaunches owed after a role start turned it off.
    SCHEMA_V53,
    // ADR 0033 §§9, 10: the embedded host's current LMCache settings.
    SCHEMA_V54,
    // ADR 0033 §7 (amendment A12): the checkpoint's model type with its
    // sizing and its digest.
    SCHEMA_V55,
    // ADR 0033 §§6, 7 (amendment A13): the stopped engine's KV a server may
    // still hold, from a restart-park until a reading shows it released.
    SCHEMA_V56,
    // ADR 0033 §6 (amendment A15): the largest GPU reading of a server
    // above its charge, which every phase's charge holds.
    SCHEMA_V57,
    // ADR 0035 §§2, 3: GPU-set resolutions, each instance's chosen set and N,
    // and the measured peak and residue keyed by N.
    SCHEMA_V58,
    // ADR 0040 §§4, 5, 7: browser sessions and one-time sign-in links.
    SCHEMA_V59,
    // ADR 0036 §§5, 6: an embeddings launch's wake canary reference.
    SCHEMA_V60,
    // ADR 0034 §§3a, 4: the reported pool basis per checkpoint, and how each
    // launch's LMCache pool was sized and whether it runs uncertified.
    SCHEMA_V61,
    // ADR 0037 §7: each launch's engine tracing decision.
    SCHEMA_V62,
    // ADR 0041 §4: an extraction launch's wake canary reference.
    SCHEMA_V63,
    // SPEC §§8.1, 17; ADR 0014 draft A24: versioned startup-evidence identity.
    SCHEMA_V64,
    // ADR 0008 / T34: sanitized source failure context, separate from reason.
    "ALTER TABLE model_sources ADD COLUMN detail TEXT NOT NULL DEFAULT '';",
    // SPEC R01/T68; ADR 0038: retain the authenticated source separately
    // from release-filtered approval, for diagnostics and live republication.
    "CREATE TABLE IF NOT EXISTS raw_host_publications (
       host_id TEXT PRIMARY KEY REFERENCES enrolled_hosts(host_id),
       config_json TEXT NOT NULL, fingerprint TEXT NOT NULL
     );",
    // ADR 0044 §§4–5: installer owners, live observations and retained bytes.
    SCHEMA_V67,
    // ADR 0046 P4 / T61: hash-only local desktop grants, separate from UI sessions.
    crate::desktop_grants::SCHEMA,
    // ADR 0050 / T62: named inference keys and their one-time default import.
    crate::schema::SCHEMA_INFERENCE_KEYS,
    // #332: proven exact-copy safetensors files excluded from loader weight sizing.
    "ALTER TABLE checkpoint_digests ADD COLUMN excluded_weight_files_json TEXT;
     ALTER TABLE checkpoint_sizes ADD COLUMN excluded_weight_files_json TEXT;",
    // SPEC §10: proven launch-time `cache_salt` isolation (e.g. llama-server `/props`).
    "CREATE TABLE IF NOT EXISTS launch_cache_salt (
       binding_id TEXT PRIMARY KEY REFERENCES runtime_bindings(id),
       supported INTEGER NOT NULL CHECK (supported IN (0, 1))
     );",
    // ADR 0053 §§5–7: durable asynchronous video jobs, artifact reservations, and callbacks.
    crate::video_jobs::SCHEMA,
];

/// The newest schema version this binary knows how to read and write.
pub fn latest_version() -> i64 {
    MIGRATIONS.len() as i64
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum IncompatibleLineage {
    #[error("lacks the released v59 UI-auth schema; pre-release extraction/0.2.0 builds used incompatible migration numbering")]
    MissingBrowserAuth,
    #[error("was stamped 67 by a desktop preview build: the desktop_grants table is present, and there is no upgrade path")]
    DesktopPreview,
    #[error("has a missing or different desktop_grants table definition for migration 68")]
    DesktopGrantsSchema,
    #[error("has a missing, unexpected or different named inference key schema for migration 69")]
    InferenceKeysSchema,
}

/// The only store facts needed for compatibility, not an integrity audit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SchemaMetadata {
    pub stamp: i64,
    pub incompatible_lineage: Option<IncompatibleLineage>,
}

/// Read migration stamps and schema lineage markers, never grant rows.
/// Live inspectors must call this within one SQLite read transaction.
pub fn schema_metadata(conn: &Connection) -> Result<SchemaMetadata, StoreError> {
    let migrations_table = conn
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'schema_migrations'",
            [],
            |_| Ok(true),
        )
        .optional()?
        .is_some();
    let stamp = if migrations_table {
        conn.query_row(
            "SELECT COALESCE(MAX(version), 0) FROM schema_migrations",
            [],
            |r| r.get(0),
        )?
    } else {
        0
    };
    // Never interpret a newer binary's schema. The desktop preview reused
    // the installer's stamp, so its grant table identifies that lineage.
    let incompatible_lineage = if !(59..=latest_version()).contains(&stamp) {
        None
    } else if stamp == 67
        && conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='desktop_grants')",
            [],
            |r| r.get::<_, bool>(0),
        )?
    {
        Some(IncompatibleLineage::DesktopPreview)
    } else if !conn.query_row(
        "SELECT COUNT(*)=2 FROM sqlite_master WHERE type='table' AND name IN ('ui_sessions','ui_signin_links')",
        [],
        |r| r.get::<_, bool>(0),
    )? {
        Some(IncompatibleLineage::MissingBrowserAuth)
    } else if stamp >= 68
        && !conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='desktop_grants' AND sql=?1)",
            [crate::desktop_grants::SCHEMA.trim().trim_end_matches(';')],
            |r| r.get::<_, bool>(0),
        )?
    {
        Some(IncompatibleLineage::DesktopGrantsSchema)
    } else if stamp >= 68 && !key_schema_matches(conn, stamp)? {
        Some(IncompatibleLineage::InferenceKeysSchema)
    } else {
        None
    };
    Ok(SchemaMetadata {
        stamp,
        incompatible_lineage,
    })
}

// ADR 0050 / T62: detect a preview stamped 68 or an incompatible v69.
// Inspect only sqlite_master, never key rows.
fn key_schema_matches(conn: &Connection, stamp: i64) -> rusqlite::Result<bool> {
    if stamp == 68 {
        return conn.query_row(
            "SELECT COUNT(*)=0 FROM sqlite_master WHERE name IN ('inference_keys','inference_keys_active','inference_default_import')",
            [], |row| row.get(0),
        );
    }
    let mut query = conn.prepare("SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE sql=?1)")?;
    for ddl in crate::schema::SCHEMA_INFERENCE_KEYS
        .trim()
        .split_terminator(';')
    {
        if !query.query_row([ddl.trim()], |row| row.get::<_, bool>(0))? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// SPEC §13.2 / T33: startup and offline inspection share this pure decision.
pub fn check_compatibility(metadata: SchemaMetadata) -> Result<(), StoreError> {
    if metadata.stamp > latest_version() {
        return Err(StoreError::FromNewerVersion {
            found: metadata.stamp,
            supported: latest_version(),
        });
    }
    if let Some(reason) = metadata.incompatible_lineage {
        return Err(StoreError::IncompatiblePrereleaseSchema {
            found: metadata.stamp,
            reason,
        });
    }
    Ok(())
}

/// Applies every migration newer than the recorded schema version.
/// Each migration runs in its own transaction together with its
/// version stamp, so a failed apply leaves the store untouched.
/// The `schema_migrations` table itself is created by v1, so on a
/// fresh (unmigrated) store its absence means version 0.
///
/// SPEC §13.2 / T33, ADR 0002: a store stamped with a version newer than
/// [`latest_version`] was migrated by a newer keystone. This binary does not know
/// that schema, so it refuses to open the store rather than read or write it
/// under assumptions that no longer hold. Nothing is written before the
/// refusal.
pub fn apply(conn: &Connection) -> Result<(), StoreError> {
    apply_through(conn, latest_version())
}

/// [`apply`], stopping after version `last`. Tests use it to build a store as
/// an older binary left it.
#[doc(hidden)]
pub fn apply_through(conn: &Connection, last: i64) -> Result<(), StoreError> {
    let metadata = schema_metadata(conn)?;
    check_compatibility(metadata)?;
    let current = metadata.stamp;
    for (index, sql) in MIGRATIONS.iter().enumerate() {
        let version = (index + 1) as i64;
        if version <= current || version > last {
            continue;
        }
        let tx = conn.unchecked_transaction()?;
        tx.execute_batch(sql)?;
        if version == 7 {
            tx.execute(
                "INSERT INTO event_meta(singleton,incarnation,retained_after) VALUES(1,?1,0)",
                [ulid::Ulid::new().to_string()],
            )?;
        }
        if version == 16 {
            crate::resource_namespace::migrate(&tx)?;
        }
        if version == 19 {
            // Owner decision 2026-09-22: carry pre-E1 state into the ADR 0014 shape.
            crate::ordinary_lifecycle::legacy_engine_config::migrate(&tx)?;
        }
        if version == 22 {
            // ADR 0013 §5: every existing deployment becomes instance 0.
            crate::instances::migrate(&tx)?;
        }
        if version == 23 {
            // ADR 0013 (I2): instance 0 takes its deployment's runtime state.
            crate::instances::migrate_v23(&tx)?;
        }
        if version == 37 {
            // ADR 0019: the GPU each instance was placed on.
            crate::instances::migrate_v37(&tx)?;
        }
        if version == 40 {
            // ADR 0014 amendment A16: the hybrid state slot beside the weights.
            crate::checkpoint_digests::migrate_v40(&tx)?;
        }
        if version == 41 {
            // ADR 0028 §5, §6: group plans, member owners, per-host digests.
            crate::groups::migrate_v41(&tx)?;
        }
        if version == 42 {
            // ADR 0028 §8, §11: member Launch handles and the failed rank.
            crate::groups::migrate_v42(&tx)?;
        }
        if version == 43 {
            // ADR 0028 §12: wake canary references and group failure codes.
            crate::groups::migrate_v43(&tx)?;
        }
        if version == 45 {
            // SPEC §6.5, §10: explicit activation, per revision and per host.
            crate::switch_state::migrate_v45(&tx)?;
        }
        if version == 46 {
            // ADR 0014 §7 (amendment of 2026-10-08): digest provenance.
            crate::checkpoint_digests::migrate_v46(&tx)?;
        }
        if version == 51 {
            // SPEC §10 (amended 2026-10-21): whether the engine answered a
            // cancelled request; old rows read as not answered.
            crate::request_lease_cancellations::migrate_v51(&tx)?;
        }
        if version == 55 {
            // ADR 0033 §7 (amendment A12): the checkpoint's model type.
            crate::checkpoint_digests::migrate_v55(&tx)?;
        }
        if version == 56 {
            // ADR 0033 §§6, 7 (amendment A13): the stopped engine's KV a
            // restart-parked server may still hold.
            crate::ordinary_lifecycle::lmcache::migrate_v56(&tx)?;
        }
        if version == 57 {
            // ADR 0033 §6 (amendment A15): the largest server GPU reading
            // above its charge.
            crate::ordinary_lifecycle::lmcache::migrate_v57(&tx)?;
        }
        if version == 58 {
            // ADR 0035 §2: each instance's chosen GPU set and its N.
            crate::instances::migrate_v58(&tx)?;
        }
        if version == 61 {
            // ADR 0034 §§3a, 4: the reported pool basis, and each launch's
            // pool sizing and certification.
            crate::checkpoint_digests::migrate_v61(&tx)?;
            crate::ordinary_lifecycle::lmcache::migrate_v61(&tx)?;
        }
        if version == 28 {
            // SPEC §6.5 (ADR 0013 amendment): the warm-residency flag.
            crate::switch_state::migrate(&tx)?;
        }
        tx.execute(
            "INSERT INTO schema_migrations(version) VALUES (?1)",
            [version],
        )?;
        tx.commit()?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    // T68 T33 T34 (SPEC R01; ADR 0038; ADR 0008): both the published
    // candidate (64) and main (65) advance without losing approved documents
    // or source failures. The authenticated raw publication starts empty.
    #[test]
    fn the_holdout_migration_preserves_existing_publications() {
        for previous in [64, 65] {
            let conn = Connection::open_in_memory().unwrap();
            apply_through(&conn, previous).unwrap();
            conn.execute(
                "INSERT INTO enrolled_hosts(host_id,host_name,key_digest,revoked) VALUES('h','host','digest',0)",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO approved_host_publications VALUES('h','original','boot','fingerprint',1)",
                [],
            )
            .unwrap();
            conn.execute_batch(
                "INSERT INTO model_sources(deployment_id,revision,host_id,source_key,state,bytes_done,bytes_total,reason,terminal,updated_at_ms)
                 VALUES('a',1,'h','sources/http/w','failed',0,0,'io_error',0,7);",
            )
            .unwrap();
            if previous == 65 {
                conn.execute_batch("UPDATE model_sources SET detail='read: weights: io_error';")
                    .unwrap();
            }
            apply(&conn).unwrap();
            let approved: String = conn
                .query_row(
                    "SELECT config_json FROM approved_host_publications WHERE host_id='h'",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(approved, "original");
            let detail: String = conn
                .query_row("SELECT detail FROM model_sources", [], |row| row.get(0))
                .unwrap();
            assert_eq!(
                detail,
                if previous == 64 {
                    ""
                } else {
                    "read: weights: io_error"
                }
            );
            let raw_count: i64 = conn
                .query_row("SELECT COUNT(*) FROM raw_host_publications", [], |row| {
                    row.get(0)
                })
                .unwrap();
            assert_eq!(raw_count, 0);
            let stamps: Vec<i64> = conn
                .prepare("SELECT version FROM schema_migrations ORDER BY version")
                .unwrap()
                .query_map([], |row| row.get(0))
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap();
            assert_eq!(stamps, (1..=latest_version()).collect::<Vec<_>>());
            apply(&conn).unwrap();
        }
    }

    // T33 T58 / ADR 0044 §4: released V66 advances to installation V67
    // without changing the released schema or retained owners.
    #[test]
    fn v66_installer_upgrade_preserves_released_schema_and_owners() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("PRAGMA foreign_keys=ON;").unwrap();
        apply_through(&conn, 64).unwrap();
        apply_through(&conn, 65).unwrap();
        apply_through(&conn, 66).unwrap();
        let source_detail: String = conn
            .query_row(
                "SELECT sql FROM sqlite_master WHERE name='model_sources'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(source_detail.contains("detail TEXT NOT NULL DEFAULT ''"));
        conn.execute_batch(
            "INSERT INTO deployments(id,name,kind,desired_state,admission_enabled,suspended,current_generation,schema_version,revision)
               VALUES('retained','retained','model','stopped',0,0,7,1,3);
             INSERT INTO resource_owners(owner_id,footprint_json,deployment_id,instance_index,member_rank)
               VALUES('retained','{}','retained',0,NULL),
                     ('deployment:retained/instance:1','{}','retained',1,NULL),
                     ('deployment:retained/instance:2/member:0','{}','retained',2,0);
             UPDATE resource_ledger_meta SET epoch=19;",
        )
        .unwrap();
        let schema = || {
            conn.prepare(
                "SELECT name,sql FROM sqlite_master
                   WHERE tbl_name <> 'resource_owners'
                     AND tbl_name NOT LIKE 'engine_install_%' ORDER BY name",
            )
            .unwrap()
            .query_map([], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?))
            })
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap()
        };
        let owners = || {
            conn.prepare(
                "SELECT owner_id,footprint_json,deployment_id,instance_index,member_rank
                   FROM resource_owners ORDER BY owner_id",
            )
            .unwrap()
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, i64>(3)?,
                    r.get::<_, Option<i64>>(4)?,
                ))
            })
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap()
        };
        let released_schema = schema();
        let retained_owners = owners();
        apply_through(&conn, 67).unwrap();
        apply_through(&conn, 67).unwrap();
        assert_eq!(schema(), released_schema);
        assert_eq!(owners(), retained_owners);
        let (version, stamps, epoch): (i64, i64, i64) = conn
            .query_row(
                "SELECT MAX(version),COUNT(*),(SELECT epoch FROM resource_ledger_meta)
                   FROM schema_migrations",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!((version, stamps, epoch), (67, 67, 19));
        let violations: bool = conn
            .prepare("PRAGMA foreign_key_check")
            .unwrap()
            .query([])
            .unwrap()
            .next()
            .unwrap()
            .is_some();
        assert!(!violations);
    }

    // T33 T58: pre-rebase development artifacts are not released upgrade inputs.
    #[test]
    fn installer_migration_refuses_unstamped_development_tables() {
        let conn = Connection::open_in_memory().unwrap();
        apply_through(&conn, 66).unwrap();
        conn.execute_batch("CREATE TABLE engine_install_charges(unreleased TEXT);")
            .unwrap();
        assert!(apply(&conn).is_err());
        let version: i64 = conn
            .query_row("SELECT MAX(version) FROM schema_migrations", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(version, 66);
        let raw: i64 = conn
            .query_row("SELECT COUNT(*) FROM raw_host_publications", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(raw, 0);
    }

    // T33: ambiguous pre-release version stamps never select a released
    // migration, including when no migration would otherwise be needed.
    #[test]
    fn prerelease_extraction_schemas_are_refused_without_writes() {
        for version in 59..=62 {
            let conn = Connection::open_in_memory().unwrap();
            apply_through(&conn, 58).unwrap();
            conn.execute_batch(SCHEMA_V60).unwrap();
            if version >= 60 {
                let tx = conn.unchecked_transaction().unwrap();
                crate::checkpoint_digests::migrate_v61(&tx).unwrap();
                crate::ordinary_lifecycle::lmcache::migrate_v61(&tx).unwrap();
                tx.commit().unwrap();
            }
            if version >= 61 {
                conn.execute_batch(SCHEMA_V62).unwrap();
            }
            if version >= 62 {
                conn.execute_batch(SCHEMA_V63).unwrap();
            }
            for stamp in 59..=version {
                conn.execute("INSERT INTO schema_migrations VALUES(?1)", [stamp])
                    .unwrap();
            }
            let schema = || {
                conn.prepare("SELECT sql FROM sqlite_master ORDER BY name")
                    .unwrap()
                    .query_map([], |r| r.get::<_, Option<String>>(0))
                    .unwrap()
                    .collect::<rusqlite::Result<Vec<_>>>()
                    .unwrap()
            };
            let changes = || {
                conn.query_row("SELECT total_changes()", [], |r| r.get::<_, i64>(0))
                    .unwrap()
            };
            let before = schema();
            let changes_before = changes();
            for last in [version, latest_version()] {
                let error = apply_through(&conn, last).unwrap_err();
                assert!(matches!(
                    &error,
                    StoreError::IncompatiblePrereleaseSchema { found, reason: IncompatibleLineage::MissingBrowserAuth } if *found == version
                ));
                let message = error.to_string();
                assert!(message.contains("pre-release extraction/0.2.0"));
                assert!(message.contains("Back up the store"));
                assert!(message.contains("recreate"));
                assert_eq!(changes(), changes_before);
                assert_eq!(schema(), before);
            }
        }
    }

    // T33: a released main v59 store keeps its authentication state while
    // acquiring all extraction integration migrations.
    #[test]
    fn released_v59_authentication_survives_the_extraction_upgrade() {
        let conn = Connection::open_in_memory().unwrap();
        apply_through(&conn, 59).unwrap();
        conn.execute_batch(
            "INSERT INTO ui_signin_links VALUES(zeroblob(32),zeroblob(32),100,7);
             INSERT INTO ui_sessions VALUES('00000000000000000000000000',
                 zeroblob(32),zeroblob(32),'browser',1,2,3);",
        )
        .unwrap();
        apply(&conn).unwrap();
        apply(&conn).unwrap();
        let session: (String, String, i64, i64, i64) = conn
            .query_row(
                "SELECT session_id,label,created_at_ms,last_seen_at_ms,cookie_refreshed_at_ms
                   FROM ui_sessions WHERE token_digest=zeroblob(32) AND admin_fingerprint=zeroblob(32)",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .unwrap();
        assert_eq!(
            session,
            (
                "00000000000000000000000000".into(),
                "browser".into(),
                1,
                2,
                3
            )
        );
        let link: (i64, i64) = conn
            .query_row(
                "SELECT expires_at_ms,consumed_at_ms FROM ui_signin_links
                  WHERE token_digest=zeroblob(32) AND admin_fingerprint=zeroblob(32)",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(link, (100, 7));
    }

    #[test]
    fn v9_preserves_history_and_enforces_association_foreign_keys() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("PRAGMA foreign_keys=ON;").unwrap();
        for (index, sql) in MIGRATIONS.iter().take(8).enumerate() {
            conn.execute_batch(sql).unwrap();
            conn.execute(
                "INSERT INTO schema_migrations(version) VALUES(?1)",
                [(index + 1) as i64],
            )
            .unwrap();
        }
        conn.execute_batch("INSERT INTO event_meta VALUES(1,'known-incarnation',12);
            INSERT INTO deployments(id,name,kind,desired_state,admission_enabled,suspended,current_generation,schema_version,revision) VALUES('retained','retained','model','stopped',0,0,7,1,3);
            UPDATE resource_ledger_meta SET epoch=19;").unwrap();
        apply(&conn).unwrap();
        apply(&conn).unwrap();
        let tables:i64=conn.query_row("SELECT count(*) FROM sqlite_master WHERE type='table' AND name='owned_launch_associations'",[],|r|r.get(0)).unwrap();
        assert_eq!(tables, 1);
        let state:(i64,i64,i64,String,i64)=conn.query_row("SELECT revision,current_generation,(SELECT epoch FROM resource_ledger_meta),(SELECT incarnation FROM event_meta),(SELECT retained_after FROM event_meta) FROM deployments WHERE id='retained'",[],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?))).unwrap();
        assert_eq!(state, (3, 7, 19, "known-incarnation".into(), 12));
        let stamps: Vec<i64> = conn
            .prepare("SELECT version FROM schema_migrations ORDER BY version")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(
            stamps,
            (1..=MIGRATIONS.len() as i64).collect::<Vec<_>>(),
            "every migration is stamped once"
        );
        assert!(conn
            .execute(
                "INSERT INTO owned_launch_associations VALUES('missing','missing','missing','{}')",
                []
            )
            .is_err());
    }

    #[test]
    fn v8_preserves_existing_database() {
        let conn = Connection::open_in_memory().unwrap();
        for (index, sql) in MIGRATIONS.iter().take(7).enumerate() {
            conn.execute_batch(sql).unwrap();
            conn.execute(
                "INSERT INTO schema_migrations(version) VALUES(?1)",
                [(index + 1) as i64],
            )
            .unwrap();
        }
        conn.execute_batch("INSERT INTO deployments(id,name,kind,desired_state,admission_enabled,suspended,current_generation,schema_version) VALUES('retained','retained','model','stopped',0,0,1,1); UPDATE resource_ledger_meta SET epoch=7;").unwrap();
        apply(&conn).unwrap();
        apply(&conn).unwrap();
        let retained:(String,i64)=conn.query_row("SELECT name,(SELECT epoch FROM resource_ledger_meta) FROM deployments WHERE id='retained'",[],|r|Ok((r.get(0)?,r.get(1)?))).unwrap();
        assert_eq!(retained, ("retained".into(), 7));
    }

    /// An existing deployment keeps its rows and is not administratively stopped by
    /// the upgrade. A migration that defaulted the flag the other way would suspend
    /// automatic activation for every deployment already running.
    #[test]
    fn v11_preserves_rows_and_leaves_them_activatable() {
        let conn = Connection::open_in_memory().unwrap();
        for (index, sql) in MIGRATIONS.iter().take(10).enumerate() {
            conn.execute_batch(sql).unwrap();
            conn.execute(
                "INSERT INTO schema_migrations(version) VALUES(?1)",
                [(index + 1) as i64],
            )
            .unwrap();
        }
        conn.execute_batch("INSERT INTO deployments(id,name,kind,desired_state,admission_enabled,suspended,current_generation,schema_version) VALUES('kept','kept','model','ready',1,0,1,1);").unwrap();
        apply(&conn).unwrap();
        apply(&conn).unwrap();
        let (name, stopped): (String, bool) = conn
            .query_row(
                "SELECT name,admin_stopped FROM deployments WHERE id='kept'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(name, "kept");
        assert!(!stopped, "an upgrade must not suspend what was running");
    }

    /// An existing deployment keeps its rows and starts with no attempts recorded.
    #[test]
    fn v12_adds_attempts_and_preserves_rows() {
        let conn = Connection::open_in_memory().unwrap();
        for (index, sql) in MIGRATIONS.iter().take(11).enumerate() {
            conn.execute_batch(sql).unwrap();
            conn.execute(
                "INSERT INTO schema_migrations(version) VALUES(?1)",
                [(index + 1) as i64],
            )
            .unwrap();
        }
        conn.execute_batch("INSERT INTO deployments(id,name,kind,desired_state,admission_enabled,suspended,current_generation,schema_version) VALUES('kept','kept','model','ready',1,0,1,1);").unwrap();
        apply(&conn).unwrap();
        apply(&conn).unwrap();
        let name: String = conn
            .query_row("SELECT name FROM deployments WHERE id='kept'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(name, "kept");
        let attempts: i64 = conn
            .query_row("SELECT COUNT(*) FROM deployment_attempts", [], |r| r.get(0))
            .unwrap();
        assert_eq!(
            attempts, 0,
            "an upgrade records no attempts against anything"
        );
    }

    #[test]
    fn migrations_apply_once_and_are_idempotent() {
        let conn = Connection::open_in_memory().unwrap();
        apply(&conn).unwrap();
        apply(&conn).unwrap();
        let (max, count): (i64, i64) = conn
            .query_row(
                "SELECT MAX(version), COUNT(*) FROM schema_migrations",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(max, MIGRATIONS.len() as i64);
        assert_eq!(count, MIGRATIONS.len() as i64);
    }

    /// SPEC §10 (amended 2026-10-21, v51): a cancellation 0.1.6 recorded is
    /// carried across unchanged and reads as not answered by the engine, so
    /// no idle reading settles it; a new row can say either, nothing else.
    // T17 T33
    #[test]
    fn v51_reads_an_existing_cancellation_as_unanswered() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("PRAGMA foreign_keys=ON;").unwrap();
        apply_through(&conn, 50).unwrap();
        conn.execute_batch(
            r#"INSERT INTO deployments(id,name,kind,desired_state,admission_enabled,suspended,current_generation,schema_version,revision) VALUES('a','a','model','ready',1,0,1,1,1);
            INSERT INTO request_leases(id,deployment_id,revision,generation,session_id,disposition,instance_index) VALUES('old','a',1,1,'s','inflight',0),('new','a',1,1,'s','inflight',0);
            INSERT INTO request_lease_cancellations(lease_id,cancelled_at_ms) VALUES('old',7);"#,
        )
        .unwrap();
        apply(&conn).unwrap();
        apply(&conn).unwrap();
        let carried: (i64, i64) = conn
            .query_row(
                "SELECT cancelled_at_ms,engine_answered FROM request_lease_cancellations WHERE lease_id='old'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(carried, (7, 0), "an old cancellation reads as unanswered");
        assert!(conn
            .execute(
                "INSERT INTO request_lease_cancellations(lease_id,cancelled_at_ms,engine_answered) VALUES('new',8,2)",
                []
            )
            .is_err());
        conn.execute(
            "INSERT INTO request_lease_cancellations(lease_id,cancelled_at_ms,engine_answered) VALUES('new',8,1)",
            [],
        )
        .unwrap();
    }

    // T46 T33 (ADR 0035 §§2, 3, v58): a peak and a residue recorded before
    // v58 are the N = 1 record; an instance placed before v58 ran at N = 1,
    // one never placed has no N; a GPU set's key may exceed 128 bytes.
    #[test]
    fn v58_reads_existing_rows_as_one_gpu_and_keys_figures_by_n() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("PRAGMA foreign_keys=ON;").unwrap();
        apply_through(&conn, 57).unwrap();
        conn.execute_batch(
            r#"INSERT INTO deployments(id,name,kind,desired_state,admission_enabled,suspended,current_generation,schema_version,revision) VALUES('a','a','model','ready',1,0,1,1,1);
            INSERT INTO startup_measurements(deployment_id,revision,host_id,installation,domain,peak_bytes,step_id,measured_at_ms) VALUES('a',1,'host-a','vllm@1','gpu0',12,'s1',7);
            INSERT INTO parked_measurements(deployment_id,revision,host_id,installation,domain,bytes,step_id,measured_at_ms) VALUES('a',1,'host-a','vllm@1','gpu0',3,'s1',7);
            INSERT OR IGNORE INTO deployment_instances(deployment_id,instance_index) VALUES('a',0),('a',1);
            UPDATE deployment_instances SET host_id='host-a',device='gpu0' WHERE deployment_id='a' AND instance_index=0;
            UPDATE deployment_instances SET host_id=NULL,device=NULL WHERE deployment_id='a' AND instance_index=1;"#,
        )
        .unwrap();
        apply(&conn).unwrap();
        apply(&conn).unwrap();
        let n = |sql: &str| conn.query_row(sql, [], |r| r.get::<_, i64>(0)).unwrap();
        assert_eq!(n("SELECT tensor_parallel FROM startup_measurements"), 1);
        assert_eq!(n("SELECT tensor_parallel FROM parked_measurements"), 1);
        let placed: Vec<Option<i64>> = conn
            .prepare("SELECT tensor_parallel FROM deployment_instances ORDER BY instance_index")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(placed, vec![Some(1), None]);
        // The same domain at N = 2 is its own record.
        conn.execute_batch("INSERT INTO startup_measurements(deployment_id,revision,host_id,installation,tensor_parallel,domain,peak_bytes,step_id,measured_at_ms) VALUES('a',1,'host-a','vllm@1',2,'gpu0',30,'s2',8);").unwrap();
        assert_eq!(n("SELECT COUNT(*) FROM startup_measurements"), 2);
        let long = ["host/26:01HXXXXXXXXXXXXXXXXXXXXXXX/device/gpu0"; 4].join(",");
        assert!(long.len() > 128);
        conn.execute(
            "UPDATE deployment_instances SET device_set=?1 WHERE instance_index=0",
            [&long],
        )
        .unwrap();
    }

    // T33 (ADR 0040 §§4, 5, 7, v59): migrating a v58 store keeps every existing
    // row, adds the session and sign-in link tables empty, and stamps the
    // store at `MIGRATIONS.len()`.
    #[test]
    fn v59_adds_ui_sessions_and_keeps_existing_rows() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("PRAGMA foreign_keys=ON;").unwrap();
        apply_through(&conn, 58).unwrap();
        conn.execute_batch(
            r#"INSERT INTO deployments(id,name,kind,desired_state,admission_enabled,suspended,current_generation,schema_version,revision) VALUES('a','a','model','ready',1,0,4,1,2);
            INSERT INTO startup_measurements(deployment_id,revision,host_id,installation,tensor_parallel,domain,peak_bytes,step_id,measured_at_ms) VALUES('a',2,'host-a','vllm@1',2,'gpu0',12,'s1',7);
            INSERT INTO enrolled_hosts(host_id,host_name,key_digest) VALUES('h1','lab','k1');"#,
        )
        .unwrap();
        let rows = |conn: &Connection| -> (i64, i64, i64, i64) {
            conn.query_row(
                "SELECT (SELECT current_generation FROM deployments WHERE id='a'),
                        (SELECT revision FROM deployments WHERE id='a'),
                        (SELECT peak_bytes FROM startup_measurements WHERE tensor_parallel=2),
                        (SELECT COUNT(*) FROM enrolled_hosts WHERE host_name='lab')",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .unwrap()
        };
        let before = rows(&conn);
        apply(&conn).unwrap();
        apply(&conn).unwrap();
        assert_eq!(rows(&conn), before);
        assert_eq!(before, (4, 2, 12, 1));
        let n = |sql: &str| conn.query_row(sql, [], |r| r.get::<_, i64>(0)).unwrap();
        assert_eq!(n("SELECT COUNT(*) FROM ui_sessions"), 0);
        assert_eq!(n("SELECT COUNT(*) FROM ui_signin_links"), 0);
        assert_eq!(
            n("SELECT MAX(version) FROM schema_migrations"),
            MIGRATIONS.len() as i64
        );
    }

    /// ADR 0019 §3 (v52): a startup peak recorded before the per-domain key
    /// keeps its value and takes the domain of its revision's one cold
    /// allocation; one whose revision is not stored is not carried over. A
    /// discrete revision can then hold one peak per domain, each kept apart.
    // T14 T26 T33
    #[test]
    fn v52_keys_startup_peaks_by_domain_and_carries_rows_across() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("PRAGMA foreign_keys=ON;").unwrap();
        apply_through(&conn, 51).unwrap();
        conn.execute_batch(
            r#"INSERT INTO deployments(id,name,kind,desired_state,admission_enabled,suspended,current_generation,schema_version,revision) VALUES('a','a','model','ready',1,0,1,1,1);
            INSERT INTO effective_revisions VALUES('a',1,'{"host":{"name":"host-a"},"resources":{"cold":{"allocations":[{"bytes":10,"domain":"unified","host_kv_bytes":0}],"devices":[]}}}','fa');
            INSERT INTO startup_measurements(deployment_id,revision,host_id,installation,peak_bytes,step_id,measured_at_ms) VALUES('a',1,'host-a','vllm@1',12,'s1',7),('gone',1,'host-a','vllm@1',9,'s0',3);"#,
        )
        .unwrap();
        apply(&conn).unwrap();
        apply(&conn).unwrap();
        let rows: Vec<(String, String, i64, String, i64)> = conn
            .prepare("SELECT deployment_id,domain,peak_bytes,step_id,measured_at_ms FROM startup_measurements")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(
            rows,
            vec![("a".into(), "unified".into(), 12, "s1".into(), 7)]
        );
        conn.execute_batch(
            "INSERT INTO startup_measurements(deployment_id,revision,host_id,installation,domain,peak_bytes,step_id,measured_at_ms) VALUES('a',1,'host-a','vllm@1','gpu0',5,'s2',8),('a',1,'host-a','vllm@1','system',6,'s2',8);",
        )
        .unwrap();
        assert!(conn
            .execute(
                "INSERT INTO startup_measurements(deployment_id,revision,host_id,installation,domain,peak_bytes,step_id,measured_at_ms) VALUES('a',1,'host-a','vllm@1','',5,'s2',8)",
                []
            )
            .is_err());
    }

    /// ADR 0033 §7 (amendment A12, v55): a sizing and a digest recorded
    /// before v55 read no model type; the columns take a bounded name, and
    /// applying v55 again changes nothing.
    // T45
    #[test]
    fn v55_adds_the_checkpoint_model_type_idempotently() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("PRAGMA foreign_keys=OFF;").unwrap();
        apply_through(&conn, 54).unwrap();
        let digest = format!("sha256:{}", "a".repeat(64));
        conn.execute(
            "INSERT INTO checkpoint_digests(deployment_id,revision,state,host_id,expected,digest,weights_bytes,provisional,diagnostic,updated_at_ms) VALUES('a',1,'recorded','h',NULL,?1,1,0,NULL,1)",
            [&digest],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO checkpoint_sizes(deployment_id,revision,host_id,weights_bytes,sized_at_ms) VALUES('a',1,'h',1,1)",
            [],
        )
        .unwrap();
        apply(&conn).unwrap();
        {
            let tx = conn.unchecked_transaction().unwrap();
            crate::checkpoint_digests::migrate_v55(&tx).unwrap();
            tx.commit().unwrap();
        }
        for table in ["checkpoint_digests", "checkpoint_sizes"] {
            let read: Option<String> = conn
                .query_row(&format!("SELECT model_type FROM {table}"), [], |r| r.get(0))
                .unwrap();
            assert_eq!(read, None, "{table}");
            conn.execute(&format!("UPDATE {table} SET model_type='qwen3'"), [])
                .unwrap();
            for bad in [String::new(), "q".repeat(129)] {
                assert!(
                    conn.execute(&format!("UPDATE {table} SET model_type=?1"), [&bad])
                        .is_err(),
                    "{table}"
                );
            }
        }
    }

    /// ADR 0033 §§6, 7 (amendment A13, v56): a launch recorded before v56
    /// holds no stopped engine's KV; the column takes `parking` or `held`
    /// only, and applying v56 again changes nothing.
    // T45
    #[test]
    fn v56_adds_the_held_kv_state_idempotently() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("PRAGMA foreign_keys=OFF;").unwrap();
        apply_through(&conn, 55).unwrap();
        conn.execute(
            "INSERT INTO launch_lmcache(binding_id,deployment_id,instance_index,generation,revision,host_id,mode,planned,planned_reason) VALUES('b','a',0,1,1,'h','auto','off','disabled')",
            [],
        )
        .unwrap();
        apply(&conn).unwrap();
        {
            let tx = conn.unchecked_transaction().unwrap();
            crate::ordinary_lifecycle::lmcache::migrate_v56(&tx).unwrap();
            tx.commit().unwrap();
        }
        let read: Option<String> = conn
            .query_row("SELECT held_kv_state FROM launch_lmcache", [], |r| r.get(0))
            .unwrap();
        assert_eq!(read, None);
        for state in ["parking", "held"] {
            conn.execute("UPDATE launch_lmcache SET held_kv_state=?1", [state])
                .unwrap();
        }
        assert!(conn
            .execute("UPDATE launch_lmcache SET held_kv_state='released'", [])
            .is_err());
    }

    /// ADR 0033 §6 (amendment A15, v57): a launch recorded before v57 holds
    /// no raised reading; the column takes a positive figure only, and
    /// applying v57 again changes nothing.
    // T45
    #[test]
    fn v57_adds_the_observed_device_figure_idempotently() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("PRAGMA foreign_keys=OFF;").unwrap();
        apply_through(&conn, 56).unwrap();
        conn.execute(
            "INSERT INTO launch_lmcache(binding_id,deployment_id,instance_index,generation,revision,host_id,mode,planned,planned_reason) VALUES('b','a',0,1,1,'h','auto','off','disabled')",
            [],
        )
        .unwrap();
        apply(&conn).unwrap();
        {
            let tx = conn.unchecked_transaction().unwrap();
            crate::ordinary_lifecycle::lmcache::migrate_v57(&tx).unwrap();
            tx.commit().unwrap();
        }
        let read: Option<i64> = conn
            .query_row(
                "SELECT observed_device_bytes FROM launch_lmcache",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(read, None);
        conn.execute("UPDATE launch_lmcache SET observed_device_bytes=1", [])
            .unwrap();
        for bad in [0, -1] {
            assert!(conn
                .execute("UPDATE launch_lmcache SET observed_device_bytes=?1", [bad])
                .is_err());
        }
    }

    /// ADR 0034 §§3a, 4 (v61): a sizing, a digest and a launch recorded
    /// before v61 read an unknown pool basis, an unknown pool source and a
    /// certified run; the columns take positive figures, a closed source and
    /// bounded text only; applying v61 again changes nothing; a reported
    /// basis reads back from the digest before the sizing.
    // T45
    #[test]
    fn v61_adds_the_pool_basis_and_certification_idempotently() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("PRAGMA foreign_keys=OFF;").unwrap();
        apply_through(&conn, 60).unwrap();
        let digest = format!("sha256:{}", "a".repeat(64));
        conn.execute(
            "INSERT INTO checkpoint_digests(deployment_id,revision,state,host_id,expected,digest,weights_bytes,provisional,diagnostic,updated_at_ms) VALUES('a',1,'recorded','h',NULL,?1,1,0,NULL,1)",
            [&digest],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO checkpoint_sizes(deployment_id,revision,host_id,weights_bytes,sized_at_ms) VALUES('a',1,'h',1,1)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO launch_lmcache(binding_id,deployment_id,instance_index,generation,revision,host_id,mode,planned,planned_reason) VALUES('b','a',0,1,1,'h','auto','off','disabled')",
            [],
        )
        .unwrap();
        apply(&conn).unwrap();
        {
            let tx = conn.unchecked_transaction().unwrap();
            crate::checkpoint_digests::migrate_v61(&tx).unwrap();
            crate::ordinary_lifecycle::lmcache::migrate_v61(&tx).unwrap();
            tx.commit().unwrap();
        }
        assert_eq!(
            crate::checkpoint_digests::recorded_pool_basis(&conn, "a", 1).unwrap(),
            None
        );
        for table in ["checkpoint_digests", "checkpoint_sizes"] {
            for bad in [0, -1] {
                assert!(conn
                    .execute(&format!("UPDATE {table} SET kv_bytes_per_token=?1"), [bad])
                    .is_err());
            }
        }
        conn.execute(
            "UPDATE checkpoint_sizes SET kv_bytes_per_token=147456,pool_context_tokens=8192",
            [],
        )
        .unwrap();
        let basis = |tokens| keystone_config::lmcache::PoolBasis {
            bytes_per_token: 147_456,
            context_tokens: tokens,
        };
        assert_eq!(
            crate::checkpoint_digests::recorded_pool_basis(&conn, "a", 1).unwrap(),
            Some(basis(8_192))
        );
        conn.execute(
            "UPDATE checkpoint_digests SET kv_bytes_per_token=147456,pool_context_tokens=32768",
            [],
        )
        .unwrap();
        assert_eq!(
            crate::checkpoint_digests::recorded_pool_basis(&conn, "a", 1).unwrap(),
            Some(basis(32_768))
        );
        let read: (Option<String>, Option<String>, Option<String>) = conn
            .query_row(
                "SELECT pool_source,uncertified,pool_model_type FROM launch_lmcache",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(read, (None, None, None));
        conn.execute(
            "UPDATE launch_lmcache SET pool_source='auto',pool_bytes_per_token=1,pool_context_tokens=1,pool_shrunk_from=1,pool_warning='w',uncertified='u',pool_unknown='x',pool_model_type='qwen3'",
            [],
        )
        .unwrap();
        for bad in [
            "pool_source='guessed'",
            "pool_bytes_per_token=0",
            "pool_shrunk_from=-1",
            "pool_warning=''",
            "uncertified=''",
            "pool_model_type=''",
            "pool_model_type=replace(hex(zeroblob(129)),'00','x')",
        ] {
            assert!(
                conn.execute(&format!("UPDATE launch_lmcache SET {bad}"), [])
                    .is_err(),
                "{bad}"
            );
        }
    }

    /// ADR 0028 §5, §6 (v41): resource owners, endpoint leases and recorded
    /// digests from v40 are carried across; members get their own owners and
    /// worker leases, and each host's digest has its own row.
    // T14 T27 T33
    #[test]
    fn v41_adds_group_tables_and_carries_rows_across() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("PRAGMA foreign_keys=ON;").unwrap();
        apply_through(&conn, 40).unwrap();
        let digest = format!("sha256:{}", "a".repeat(64));
        conn.execute_batch(
            r#"INSERT INTO deployments(id,name,kind,desired_state,admission_enabled,suspended,current_generation,schema_version,revision) VALUES('a','a','model','ready',1,0,1,1,1);
            INSERT INTO effective_revisions VALUES('a',1,'{"host":{"name":"host-a"}}','fa');
            INSERT INTO resource_owners(owner_id,footprint_json,deployment_id,instance_index) VALUES('a','{}','a',0),('deployment:a/instance:1','{}','a',1);
            INSERT INTO runtime_bindings(id,deployment_id,revision,incarnation,ownership,binding_json,identities_json,state) VALUES('binding-a','a',1,'ia','managed','{}','[]','live');
            INSERT INTO endpoint_leases(host_id,host,port,binding_id) VALUES('host-a','127.0.0.1',20000,'binding-a');"#,
        )
        .unwrap();
        conn.execute(
            "INSERT INTO checkpoint_digests(deployment_id,revision,state,host_id,expected,digest,weights_bytes,provisional,diagnostic,updated_at_ms) VALUES('a',1,'recorded','host-a',NULL,?1,10,0,NULL,5)",
            [&digest],
        )
        .unwrap();
        apply(&conn).unwrap();
        apply(&conn).unwrap();
        let owners: Vec<(String, u32, Option<u32>)> = conn
            .prepare(
                "SELECT owner_id,instance_index,member_rank FROM resource_owners ORDER BY owner_id",
            )
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(
            owners,
            vec![
                ("a".into(), 0, None),
                ("deployment:a/instance:1".into(), 1, None)
            ]
        );
        let lease: (String, Option<String>) = conn
            .query_row(
                "SELECT binding_id,group_owner FROM endpoint_leases WHERE port=20000",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(lease, ("binding-a".into(), None));
        let host_digest: (String, String, i64) = conn
            .query_row("SELECT host_id,digest,recorded_at_ms FROM checkpoint_host_digests WHERE deployment_id='a' AND revision=1", [], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })
            .unwrap();
        assert_eq!(host_digest, ("host-a".into(), digest, 5));
        // Members of one instance each get an owner; a second instance-form
        // owner of the same instance, or a member owner in the wrong form, is refused.
        conn.execute("INSERT INTO resource_owners(owner_id,footprint_json,deployment_id,instance_index,member_rank) VALUES('deployment:a/instance:2/member:0','{}','a',2,0),('deployment:a/instance:2/member:1','{}','a',2,1)", []).unwrap();
        assert!(conn.execute("INSERT INTO resource_owners(owner_id,footprint_json,deployment_id,instance_index,member_rank) VALUES('deployment:a/instance:2/member:3','{}','a',2,2)", []).is_err());
        assert!(conn.execute("INSERT INTO resource_owners(owner_id,footprint_json,deployment_id,instance_index) VALUES('a2','{}','a',0)", []).is_err());
        // A lease is held by a binding or by a group member, never both or neither.
        conn.execute("INSERT INTO endpoint_leases(host_id,host,port,binding_id,group_owner) VALUES('host-b','127.0.0.1',8100,NULL,'deployment:a/instance:2/member:1')", []).unwrap();
        assert!(conn.execute("INSERT INTO endpoint_leases(host_id,host,port,binding_id,group_owner) VALUES('host-b','127.0.0.1',8101,NULL,NULL)", []).is_err());
        assert!(conn.execute("INSERT INTO endpoint_leases(host_id,host,port,binding_id,group_owner) VALUES('host-b','127.0.0.1',8100,'binding-a',NULL)", []).is_err());
        // Group member states are closed.
        conn.execute(
            "INSERT INTO group_plans(deployment_id,instance_index,generation,plan_json,rendezvous_host,rendezvous_port,state) VALUES('a',2,1,'{}','host-a',25000,'active')",
            [],
        )
        .unwrap();
        assert!(conn.execute("INSERT INTO group_members(deployment_id,instance_index,generation,rank,host_id,owner_id,state) VALUES('a',2,1,0,'host-a','deployment:a/instance:2/member:0','gone')", []).is_err());
        conn.execute("INSERT INTO group_members(deployment_id,instance_index,generation,rank,host_id,owner_id,state) VALUES('a',2,1,0,'host-a','deployment:a/instance:2/member:0','reserved')", []).unwrap();
        // ADR 0028 §8, §11: a dispatched member is marked so durably; a
        // reserved one was never dispatched, and identities are recorded only
        // for a dispatched member.
        for (state, dispatched, identities) in [
            ("reserved", 1, None),
            ("dispatching", 0, None),
            ("dispatching", 1, Some("[]")),
            ("launched", 1, None),
            ("uncertain", 0, Some("[]")),
        ] {
            assert!(
                conn.execute(
                    "INSERT INTO group_members(deployment_id,instance_index,generation,rank,host_id,owner_id,state,dispatched,identities_json) VALUES('a',2,1,1,'host-b','deployment:a/instance:2/member:1',?1,?2,?3)",
                    rusqlite::params![state, dispatched, identities],
                )
                .is_err(),
                "{state} {dispatched} {identities:?}"
            );
        }
        conn.execute("INSERT INTO group_members(deployment_id,instance_index,generation,rank,host_id,owner_id,state,dispatched) VALUES('a',2,1,1,'host-b','deployment:a/instance:2/member:1','uncertain',1)", []).unwrap();
        // One unsettled plan holds a rendezvous port on its head.
        assert!(conn
            .execute(
                "INSERT INTO group_plans(deployment_id,instance_index,generation,plan_json,rendezvous_host,rendezvous_port,state) VALUES('a',3,1,'{}','host-a',25000,'active')",
                []
            )
            .is_err());
    }

    /// ADR 0028 §8, §11 (v42): a v41 store's members keep their rows and gain
    /// an empty Launch handle; its plans gain no failed rank. Applying again
    /// changes nothing.
    // T31 T33
    #[test]
    fn v42_adds_member_launch_handles_and_the_failed_rank() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("PRAGMA foreign_keys=ON;").unwrap();
        apply_through(&conn, 41).unwrap();
        conn.execute_batch(
            r#"INSERT INTO deployments(id,name,kind,desired_state,admission_enabled,suspended,current_generation,schema_version,revision) VALUES('a','a','model','ready',1,0,1,1,1);
            INSERT INTO group_plans VALUES('a',0,1,'{}','host-a',25000,'active');
            INSERT INTO group_members(deployment_id,instance_index,generation,rank,host_id,owner_id,state,dispatched) VALUES('a',0,1,1,'host-b','deployment:a/instance:0/member:1','dispatching',1);"#,
        )
        .unwrap();
        apply(&conn).unwrap();
        apply(&conn).unwrap();
        let (handle, failed): (Option<String>, Option<u32>) = conn
            .query_row(
                "SELECT m.launch_handle,p.failed_rank FROM group_members m JOIN group_plans p USING(deployment_id,instance_index,generation)",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!((handle, failed), (None, None));
        assert!(conn
            .execute("UPDATE group_plans SET failed_rank=-1", [])
            .is_err());
    }

    /// ADR 0028 §12 (v43): a v42 store's plans keep their rows and gain no
    /// canary reference and no failure code; the failure code is closed; the
    /// data step applied again (or the whole set re-run) changes nothing.
    // T20 T33
    #[test]
    fn v43_adds_canary_references_and_closed_failure_codes_idempotently() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("PRAGMA foreign_keys=ON;").unwrap();
        apply_through(&conn, 42).unwrap();
        conn.execute_batch(
            r#"INSERT INTO deployments(id,name,kind,desired_state,admission_enabled,suspended,current_generation,schema_version,revision) VALUES('a','a','model','ready',1,0,1,1,1);
            INSERT INTO group_plans(deployment_id,instance_index,generation,plan_json,rendezvous_host,rendezvous_port,state) VALUES('a',0,1,'{}','host-a',25000,'active');"#,
        )
        .unwrap();
        apply(&conn).unwrap();
        apply(&conn).unwrap();
        {
            let tx = conn.unchecked_transaction().unwrap();
            crate::groups::migrate_v43(&tx).unwrap();
            tx.commit().unwrap();
        }
        let (canary, code): (Option<String>, Option<String>) = conn
            .query_row(
                "SELECT canary_json,failure_code FROM group_plans WHERE deployment_id='a'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!((canary, code), (None, None));
        let columns: i64 = conn
            .query_row(
                "SELECT count(*) FROM pragma_table_info('group_plans') WHERE name IN ('canary_json','failure_code')",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(columns, 2);
        assert!(conn
            .execute("UPDATE group_plans SET failure_code='anything'", [])
            .is_err());
        // ADR 0028 §11 (decided 2026-10-06, Task 19b): `group_stalled` joins
        // the closed list of the unreleased v43 column.
        for code in [
            "group_member_failed",
            "group_wake_mismatch",
            "group_stalled",
        ] {
            conn.execute("UPDATE group_plans SET failure_code=?1", [code])
                .unwrap();
        }
    }

    /// SPEC §6.5, §10 (v45): a revision accepted before explicit activation
    /// existed reads `on_demand`; the column takes only the two policies; the
    /// host table lists only `explicit`; reapplying changes nothing.
    // T10 T33
    #[test]
    fn v45_adds_activation_on_demand_for_existing_revisions_idempotently() {
        let conn = Connection::open_in_memory().unwrap();
        // The revision row stands alone as a fixture, without its effective
        // revision.
        conn.execute_batch("PRAGMA foreign_keys=OFF;").unwrap();
        apply_through(&conn, 44).unwrap();
        conn.execute_batch(
            r#"INSERT INTO deployments(id,name,kind,desired_state,admission_enabled,suspended,current_generation,schema_version,revision) VALUES('a','a','model','ready',1,0,1,1,1);
            INSERT INTO deployment_revision_instances(deployment_id,revision,instances,placement_json) VALUES('a',1,1,'{"hosts":null,"selector":{},"strategy":"spread","max_per_host":null}');"#,
        )
        .unwrap();
        apply(&conn).unwrap();
        apply(&conn).unwrap();
        {
            let tx = conn.unchecked_transaction().unwrap();
            crate::switch_state::migrate_v45(&tx).unwrap();
            tx.commit().unwrap();
        }
        let activation: String = conn
            .query_row(
                "SELECT activation FROM deployment_revision_instances WHERE deployment_id='a'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(activation, "on_demand");
        assert!(!crate::switch_state::is_explicit_activation(&conn, "a").unwrap());
        assert!(conn
            .execute(
                "UPDATE deployment_revision_instances SET activation='manual'",
                []
            )
            .is_err());
        assert!(conn
            .execute(
                "INSERT INTO host_activation_policies(host_id,activation) VALUES('h','on_demand')",
                []
            )
            .is_err());
        conn.execute(
            "UPDATE deployment_revision_instances SET activation='explicit'",
            [],
        )
        .unwrap();
        assert!(crate::switch_state::is_explicit_activation(&conn, "a").unwrap());
    }

    /// ADR 0014 §7 (amendment of 2026-10-08, v46): a digest recorded before
    /// provenance was kept was measured; a pending one has none. The column
    /// takes only the closed names, and applying v46 again changes nothing.
    // T34
    #[test]
    fn v46_marks_earlier_digests_measured_idempotently() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("PRAGMA foreign_keys=OFF;").unwrap();
        apply_through(&conn, 45).unwrap();
        let digest = format!("sha256:{}", "a".repeat(64));
        conn.execute(
            "INSERT INTO checkpoint_digests(deployment_id,revision,state,host_id,expected,digest,weights_bytes,provisional,diagnostic,updated_at_ms) VALUES('a',1,'recorded','h',NULL,?1,1,0,NULL,1),('b',1,'pending','h',NULL,NULL,NULL,0,NULL,1)",
            [&digest],
        )
        .unwrap();
        apply(&conn).unwrap();
        {
            let tx = conn.unchecked_transaction().unwrap();
            crate::checkpoint_digests::migrate_v46(&tx).unwrap();
            tx.commit().unwrap();
        }
        let provenance = |id: &str| -> Option<String> {
            conn.query_row(
                "SELECT provenance FROM checkpoint_digests WHERE deployment_id=?1",
                [id],
                |r| r.get(0),
            )
            .unwrap()
        };
        assert_eq!(provenance("a").as_deref(), Some("measured"));
        assert_eq!(provenance("b"), None);
        for name in ["measured", "fetched", "declared_trusted"] {
            conn.execute(
                "UPDATE checkpoint_digests SET provenance=?1 WHERE deployment_id='a'",
                [name],
            )
            .unwrap();
        }
        assert!(conn
            .execute(
                "UPDATE checkpoint_digests SET provenance='guessed' WHERE deployment_id='a'",
                []
            )
            .is_err());
    }

    /// ADR 0028 §6 (v41): every measured digest is carried into the per-host
    /// table, `unusable` included (the measurement path writes its digest,
    /// host and time when the derived memory request cannot be resolved);
    /// only a `pending` row, which has measured nothing, is not.
    // T14
    #[test]
    fn v41_carries_every_measured_digest_including_unusable() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("PRAGMA foreign_keys=ON;").unwrap();
        apply_through(&conn, 40).unwrap();
        conn.execute_batch(
            r#"INSERT INTO deployments(id,name,kind,desired_state,admission_enabled,suspended,current_generation,schema_version,revision) VALUES('a','a','model','ready',1,0,1,1,3);
            INSERT INTO effective_revisions VALUES('a',1,'{"host":{"name":"host-a"}}','fa'),('a',2,'{"host":{"name":"host-b"}}','fb'),('a',3,'{"host":{"name":"host-c"}}','fc');"#,
        )
        .unwrap();
        let measured = |c: char| format!("sha256:{}", c.to_string().repeat(64));
        for (revision, state, host, digest, weights, at) in [
            (1, "unusable", "host-a", Some(measured('a')), None, 7),
            (2, "mismatch", "host-b", Some(measured('b')), Some(10), 8),
            (3, "pending", "host-c", None, None, 9),
        ] {
            conn.execute(
                "INSERT INTO checkpoint_digests(deployment_id,revision,state,host_id,expected,digest,weights_bytes,provisional,diagnostic,updated_at_ms) VALUES('a',?1,?2,?3,NULL,?4,?5,0,NULL,?6)",
                rusqlite::params![revision, state, host, digest, weights, at],
            )
            .unwrap();
        }
        apply(&conn).unwrap();
        apply(&conn).unwrap();
        let rows: Vec<(i64, String, String, i64)> = conn
            .prepare("SELECT revision,host_id,digest,recorded_at_ms FROM checkpoint_host_digests WHERE deployment_id='a' ORDER BY revision")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(
            rows,
            vec![
                (1, "host-a".into(), measured('a'), 7),
                (2, "host-b".into(), measured('b'), 8),
            ]
        );
    }

    #[test]
    fn v3_upgrade_preserves_legacy_rows_and_sets_revision() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(crate::schema::SCHEMA_V1).unwrap();
        conn.execute_batch(crate::schema::SCHEMA_V2).unwrap();
        conn.execute_batch(
            "INSERT INTO schema_migrations VALUES (1), (2);
            INSERT INTO deployments(id, name, kind, desired_state, admission_enabled,
              suspended, current_generation, schema_version)
            VALUES ('a', 'a', 'model', 'stopped', 1, 0, 1, 1);
            INSERT INTO owners(id, kind, deployment_id) VALUES ('a', 'model', 'a');
            INSERT INTO reservations(owner_id, domain_id, bytes, phase)
            VALUES ('a', 'system', 64, 'activation');",
        )
        .unwrap();
        apply(&conn).unwrap();
        apply(&conn).unwrap();
        let revision: i64 = conn
            .query_row("SELECT revision FROM deployments WHERE id='a'", [], |r| {
                r.get(0)
            })
            .unwrap();
        let bytes: i64 = conn
            .query_row(
                "SELECT bytes FROM reservations WHERE owner_id='a'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let epoch: i64 = conn
            .query_row(
                "SELECT epoch FROM resource_ledger_meta WHERE singleton=1",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!((revision, bytes, epoch), (1, 64, 0));
    }

    #[test]
    fn v4_dispatch_schema() {
        let conn = Connection::open_in_memory().unwrap();
        apply(&conn).unwrap();
        apply(&conn).unwrap();
        let state: (i64, String) = conn
            .query_row(
                "SELECT epoch, session_id FROM coordinator_session WHERE singleton=1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(state, (0, String::new()));
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM request_leases", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 0);
    }

    #[test]
    fn v5_lifecycle_schema() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        apply(&conn).unwrap();
        apply(&conn).unwrap();
        for table in [
            "runtime_bindings",
            "endpoint_leases",
            "lifecycle_runs",
            "lifecycle_claims",
            "lifecycle_steps",
            "lifecycle_evidence",
        ] {
            let count: i64 = conn
                .query_row(
                    "SELECT count(*) FROM sqlite_master WHERE type='table' AND name=?1",
                    [table],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(count, 1, "{table}");
        }
    }

    #[test]
    fn v6_management_schema() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        apply(&conn).unwrap();
        apply(&conn).unwrap();
        for table in [
            "deployment_routes",
            "command_receipts",
            "effective_revisions",
            "host_resource_policies",
        ] {
            let count: i64 = conn
                .query_row(
                    "SELECT count(*) FROM sqlite_master WHERE type='table' AND name=?1",
                    [table],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(count, 1, "{table}");
        }
    }

    #[test]
    fn v7_event_schema_initializes_one_stable_incarnation() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        apply(&conn).unwrap();
        let first: (i64, String, i64) = conn
            .query_row(
                "SELECT COUNT(*),incarnation,retained_after FROM event_meta",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        apply(&conn).unwrap();
        let second: (i64, String, i64) = conn
            .query_row(
                "SELECT COUNT(*),incarnation,retained_after FROM event_meta",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(first, second);
        assert_eq!((first.0, first.2), (1, 0));
        assert_eq!(first.1.len(), 26);
    }

    /// SPEC §3 (v21): endpoint leases are keyed per host. Existing leases keep
    /// their binding, address and port and take their binding's placed host;
    /// afterwards two hosts may lease the same port, one host may not twice.
    // T24 T29
    #[test]
    fn v21_keys_endpoint_leases_per_host_and_carries_rows_across() {
        let conn = Connection::open_in_memory().unwrap();
        for (index, sql) in MIGRATIONS.iter().take(20).enumerate() {
            conn.execute_batch(sql).unwrap();
            conn.execute(
                "INSERT INTO schema_migrations(version) VALUES(?1)",
                [(index + 1) as i64],
            )
            .unwrap();
        }
        conn.execute_batch(
            r#"INSERT INTO deployments(id,name,kind,desired_state,admission_enabled,suspended,current_generation,schema_version,revision) VALUES('a','a','model','ready',1,0,1,1,1),('b','b','model','ready',1,0,1,1,1),('f1','f1','model','ready',1,0,1,1,1);
            INSERT INTO effective_revisions VALUES('a',1,'{"host":{"name":"host-a"}}','fa'),('b',1,'{"host":{"name":"host-b"}}','fb');
            INSERT INTO runtime_bindings(id,deployment_id,revision,incarnation,ownership,binding_json,identities_json,state) VALUES('binding-a','a',1,'ia','managed','{}','[]','live'),('binding-b','b',1,'ib','managed','{}','[]','live'),('binding-f1','f1',1,'if1','managed','{}','[]','live');
            INSERT INTO endpoint_leases VALUES('127.0.0.1',20000,'binding-a'),('127.0.0.1',20001,'binding-b'),('127.0.0.1',20002,'binding-f1');"#,
        )
        .unwrap();
        apply(&conn).unwrap();
        apply(&conn).unwrap();
        let rows: Vec<(String, String, i64, String)> = conn
            .prepare("SELECT host_id,host,port,binding_id FROM endpoint_leases ORDER BY binding_id")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(
            rows,
            vec![
                (
                    "host-a".into(),
                    "127.0.0.1".into(),
                    20000,
                    "binding-a".into()
                ),
                (
                    "host-b".into(),
                    "127.0.0.1".into(),
                    20001,
                    "binding-b".into()
                ),
                ("".into(), "127.0.0.1".into(), 20002, "binding-f1".into()),
            ]
        );
        // Another host's range is its own: host-b may lease host-a's port.
        conn.execute(
            "INSERT INTO runtime_bindings(id,deployment_id,revision,incarnation,ownership,binding_json,identities_json,state) VALUES('binding-b2','b',1,'ib2','managed','{}','[]','released')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO endpoint_leases(host_id,host,port,binding_id) VALUES('host-b','127.0.0.1',20000,'binding-b2')",
            [],
        )
        .unwrap();
        assert!(conn
            .execute(
                "INSERT INTO endpoint_leases(host_id,host,port,binding_id) VALUES('host-a','127.0.0.1',20000,'binding-b2')",
                [],
            )
            .is_err());
    }

    /// ADR 0013 §4 (v26): the host launch-claims record is rebuilt to accept
    /// `per_instance`; a v25 row is carried across unchanged, and any other
    /// mode is still refused.
    // T24 T33
    #[test]
    fn v26_widens_host_launch_claims_and_carries_rows_across() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("PRAGMA foreign_keys=ON;").unwrap();
        for (index, sql) in MIGRATIONS.iter().take(25).enumerate() {
            conn.execute_batch(sql).unwrap();
            conn.execute(
                "INSERT INTO schema_migrations(version) VALUES(?1)",
                [(index + 1) as i64],
            )
            .unwrap();
        }
        conn.execute_batch(
            "INSERT INTO enrolled_hosts(host_id,host_name,key_digest,revoked) VALUES('a','a','k',0),('b','b','k',0);
             INSERT INTO host_launch_claims VALUES('a','per_launch',7);",
        )
        .unwrap();
        assert!(conn
            .execute(
                "INSERT INTO host_launch_claims VALUES('b','per_instance',8)",
                []
            )
            .is_err());
        apply(&conn).unwrap();
        apply(&conn).unwrap();
        let rows: Vec<(String, String, i64)> = conn
            .prepare("SELECT host_id,mode,recorded_at_ms FROM host_launch_claims ORDER BY host_id")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(rows, vec![("a".into(), "per_launch".into(), 7)]);
        conn.execute(
            "INSERT INTO host_launch_claims VALUES('b','per_instance',8)",
            [],
        )
        .unwrap();
        assert!(conn
            .execute(
                "UPDATE host_launch_claims SET mode='per_host' WHERE host_id='a'",
                []
            )
            .is_err());
        assert!(conn
            .execute(
                "INSERT INTO host_launch_claims VALUES('missing','per_launch',9)",
                []
            )
            .is_err());
    }

    /// v30 (router review item 14): drain intents are added beside the v24
    /// markers; a v29 store's markers are carried across unchanged, and an
    /// intent needs no operation.
    // T10 T33
    #[test]
    fn v30_adds_drain_intents_and_keeps_v24_markers() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("PRAGMA foreign_keys=ON;").unwrap();
        for (index, sql) in MIGRATIONS.iter().take(29).enumerate() {
            conn.execute_batch(sql).unwrap();
            conn.execute(
                "INSERT INTO schema_migrations(version) VALUES(?1)",
                [(index + 1) as i64],
            )
            .unwrap();
        }
        conn.execute_batch(
            "INSERT INTO operations(id,kind,state) VALUES('op','ordinary_cleanup','running');
             INSERT INTO host_drains VALUES('lab','op',7);",
        )
        .unwrap();
        apply(&conn).unwrap();
        apply(&conn).unwrap();
        let version: i64 = conn
            .query_row("SELECT MAX(version) FROM schema_migrations", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(version, MIGRATIONS.len() as i64);
        let marker: (String, String, i64) = conn
            .query_row(
                "SELECT host_id,operation_id,recorded_at_ms FROM host_drains",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(marker, ("lab".into(), "op".into(), 7));
        conn.execute(
            "INSERT INTO host_drain_intents(host_id,drain_key,recorded_at_ms) VALUES('lab','k',8)",
            [],
        )
        .unwrap();
        assert!(conn
            .execute(
                "INSERT INTO host_drain_intents(host_id,drain_key,recorded_at_ms) VALUES('','k',8)",
                []
            )
            .is_err());
        assert!(conn
            .execute(
                "UPDATE host_drain_intents SET completed_at_ms=-1 WHERE host_id='lab'",
                []
            )
            .is_err());
    }

    /// ADR 0018 §4: v35 adds profile retirements to an existing v34 store in
    /// place. The v34 host version rows are carried across, the new tables
    /// enforce their bounds, and a retirement's stops go with it.
    // T33
    #[test]
    fn v35_adds_profile_retirements_and_keeps_v34_rows() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("PRAGMA foreign_keys=ON;").unwrap();
        for (index, sql) in MIGRATIONS.iter().take(34).enumerate() {
            conn.execute_batch(sql).unwrap();
            conn.execute(
                "INSERT INTO schema_migrations(version) VALUES(?1)",
                [(index + 1) as i64],
            )
            .unwrap();
        }
        conn.execute_batch(
            "INSERT INTO enrolled_hosts(host_id,host_name,key_digest,revoked) VALUES('lab','lab','key',0);
             INSERT INTO host_versions VALUES('lab','0.4.0','supported','','[]',7);
             INSERT INTO operations(id,kind,state) VALUES('op','ordinary_cleanup','running');",
        )
        .unwrap();
        apply(&conn).unwrap();
        apply(&conn).unwrap();
        let version: i64 = conn
            .query_row("SELECT MAX(version) FROM schema_migrations", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(version, latest_version());
        let kept: (String, i64) = conn
            .query_row(
                "SELECT binary_version,recorded_at_ms FROM host_versions WHERE host_id='lab'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(kept, ("0.4.0".into(), 7));
        conn.execute_batch(
            "INSERT INTO profile_retirements VALUES('lab','local','k','retiring',8,9);
             INSERT INTO profile_retirement_stops VALUES('lab','local','op');",
        )
        .unwrap();
        for bad in [
            "INSERT INTO profile_retirements VALUES('','p','k','retiring',8,9)",
            "INSERT INTO profile_retirements VALUES('lab','p','k','gone',8,9)",
            "INSERT INTO profile_retirements VALUES('lab','p','k','retiring',8,7)",
            "INSERT INTO profile_retirement_stops VALUES('lab','absent','op')",
            "INSERT INTO profile_retirement_stops VALUES('lab','local','no-such-op')",
        ] {
            assert!(conn.execute(bad, []).is_err(), "{bad}");
        }
        conn.execute("DELETE FROM profile_retirements", []).unwrap();
        let stops: i64 = conn
            .query_row("SELECT COUNT(*) FROM profile_retirement_stops", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(stops, 0, "a retirement's stops are removed with it");
    }

    /// ADR 0011: the qualification tables are dropped. A v12 store with rows in the
    /// surviving tables keeps them; none of the dropped tables remain.
    #[test]
    fn v13_drops_qualification_tables_and_preserves_rows() {
        let conn = Connection::open_in_memory().unwrap();
        for (index, sql) in MIGRATIONS.iter().take(12).enumerate() {
            conn.execute_batch(sql).unwrap();
            conn.execute(
                "INSERT INTO schema_migrations(version) VALUES(?1)",
                [(index + 1) as i64],
            )
            .unwrap();
        }
        conn.execute_batch(
            "INSERT INTO deployments(id,name,kind,desired_state,admission_enabled,suspended,current_generation,schema_version) VALUES('kept','kept','model','ready',1,0,1,1);",
        )
        .unwrap();
        apply(&conn).unwrap();
        apply(&conn).unwrap();
        let name: String = conn
            .query_row("SELECT name FROM deployments WHERE id='kept'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(name, "kept");
        for table in [
            "qualification_evidence_refs",
            "qualification_ready_probes",
            "qualification_request_attempts",
            "qualification_request_results",
            "qualification_case_actions",
            "qualification_parked_status",
            "candidate_cleanup_actions",
            "qualifications",
            "qualification_runs",
            "host_qualification_policies",
        ] {
            let present: bool = conn
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1)",
                    [table],
                    |r| r.get(0),
                )
                .unwrap();
            assert!(!present, "{table} must be dropped");
        }
        for table in [
            "owned_launch_associations",
            "request_leases",
            "deployment_attempts",
        ] {
            let present: bool = conn
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1)",
                    [table],
                    |r| r.get(0),
                )
                .unwrap();
            assert!(present, "{table} must stay");
        }
    }

    /// Spec §3: an existing deployment and its binding keep their rows, and the new
    /// `engine_secrets` table exists for the encrypted-key path to use.
    // T39
    #[test]
    fn v14_adds_engine_secrets_and_preserves_rows() {
        let conn = Connection::open_in_memory().unwrap();
        for (index, sql) in MIGRATIONS.iter().take(13).enumerate() {
            conn.execute_batch(sql).unwrap();
            conn.execute(
                "INSERT INTO schema_migrations(version) VALUES(?1)",
                [(index + 1) as i64],
            )
            .unwrap();
        }
        conn.execute_batch(
            "INSERT INTO deployments(id,name,kind,desired_state,admission_enabled,suspended,current_generation,schema_version) VALUES('kept','kept','model','ready',1,0,1,1);
            INSERT INTO runtime_bindings(id,deployment_id,revision,incarnation,ownership,binding_json,identities_json,state) VALUES('binding','kept',1,'incarnation','managed','{}','[]','reserved');",
        )
        .unwrap();
        apply(&conn).unwrap();
        apply(&conn).unwrap();
        let name: String = conn
            .query_row("SELECT name FROM deployments WHERE id='kept'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(name, "kept");
        let binding: String = conn
            .query_row(
                "SELECT id FROM runtime_bindings WHERE id='binding'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(binding, "binding");
        let present: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='engine_secrets')",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(present, "engine_secrets must exist");
    }

    /// Spec §4.2 (ordinary launch design): a v14 store's engine secret was a
    /// vLLM inference key; the v15 rebuild carries it across under the
    /// `inference` role with its sealed bytes intact, and the table then
    /// accepts one row per role for a binding.
    // T39
    #[test]
    fn v15_roles_engine_secrets_and_carries_rows_across() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("PRAGMA foreign_keys=ON;").unwrap();
        for (index, sql) in MIGRATIONS.iter().take(14).enumerate() {
            conn.execute_batch(sql).unwrap();
            conn.execute(
                "INSERT INTO schema_migrations(version) VALUES(?1)",
                [(index + 1) as i64],
            )
            .unwrap();
        }
        conn.execute_batch(
            "INSERT INTO deployments(id,name,kind,desired_state,admission_enabled,suspended,current_generation,schema_version) VALUES('kept','kept','model','ready',1,0,1,1);
            INSERT INTO runtime_bindings(id,deployment_id,revision,incarnation,ownership,binding_json,identities_json,state) VALUES('binding','kept',1,'incarnation','managed','{}','[]','reserved');
            INSERT INTO engine_secrets VALUES('binding','incarnation',zeroblob(24),x'00');",
        )
        .unwrap();
        apply(&conn).unwrap();
        apply(&conn).unwrap();
        let row: (String, String, i64) = conn
            .query_row(
                "SELECT role,incarnation,length(nonce) FROM engine_secrets WHERE binding_id='binding'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(row, ("inference".into(), "incarnation".into(), 24));
        // One row per role: the second insert for the other role succeeds, and
        // the check constraint refuses a role outside the pair.
        conn.execute(
            "INSERT INTO engine_secrets VALUES('binding','admin','incarnation',zeroblob(24),x'01')",
            [],
        )
        .unwrap();
        assert!(conn
            .execute(
                "INSERT INTO engine_secrets VALUES('binding','root','incarnation',zeroblob(24),x'02')",
                []
            )
            .is_err());
        // The foreign key to runtime_bindings survives the rebuild.
        assert!(conn
            .execute(
                "INSERT INTO engine_secrets VALUES('missing','inference','i',zeroblob(24),x'03')",
                []
            )
            .is_err());
    }

    /// ADR 0008 amendment 2026-10-08 (v47): a v46 store's source rows are
    /// kept exactly, and one host may then hold a second row for the same
    /// revision under another key (its drafter), never two under one key.
    // T14 T33
    #[test]
    fn v47_keys_model_sources_by_source_and_keeps_every_row() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("PRAGMA foreign_keys=ON;").unwrap();
        apply_through(&conn, 46).unwrap();
        conn.execute_batch(
            "INSERT INTO model_sources VALUES('a',1,'lab','sources/http/w','failed',0,0,'hash_mismatch',1,7);",
        )
        .unwrap();
        assert!(conn
            .execute_batch(
                "INSERT INTO model_sources VALUES('a',1,'lab','sources/http/d','pending',0,0,NULL,0,8);"
            )
            .is_err());
        // This test owns the v47 row shape; later migrations add columns.
        apply_through(&conn, 47).unwrap();
        apply_through(&conn, 47).unwrap();
        let kept: (String, String, Option<String>, bool, i64) = conn
            .query_row(
                "SELECT source_key,state,reason,terminal,updated_at_ms FROM model_sources WHERE deployment_id='a'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .unwrap();
        assert_eq!(
            kept,
            (
                "sources/http/w".into(),
                "failed".into(),
                Some("hash_mismatch".into()),
                true,
                7
            )
        );
        conn.execute_batch(
            "INSERT INTO model_sources VALUES('a',1,'lab','sources/http/d','pending',0,0,NULL,0,8);",
        )
        .unwrap();
        assert!(conn
            .execute_batch(
                "INSERT INTO model_sources VALUES('a',1,'lab','sources/http/d','pending',0,0,NULL,0,9);"
            )
            .is_err());
        assert!(conn
            .execute_batch(
                "INSERT INTO model_sources VALUES('a',1,'lab','elsewhere/d','pending',0,0,NULL,0,9);"
            )
            .is_err());
    }

    // T14 T33 (ADR 0008): older source failures survive diagnostic transport
    // migration with an empty detail, and applying it again is harmless.
    #[test]
    fn v65_preserves_source_failures_without_detail() {
        let conn = Connection::open_in_memory().unwrap();
        apply_through(&conn, 64).unwrap();
        conn.execute_batch(
            "INSERT INTO model_sources VALUES('a',1,'host','sources/http/w','failed',0,0,'io_error',0,7);",
        ).unwrap();
        apply(&conn).unwrap();
        apply(&conn).unwrap();
        let kept: (String, String, String, i64) = conn.query_row(
            "SELECT state,reason,detail,updated_at_ms FROM model_sources WHERE deployment_id='a'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        ).unwrap();
        assert_eq!(kept, ("failed".into(), "io_error".into(), String::new(), 7));
    }

    // T20, T43 (ADR 0030 §4): a v48 completion reference is carried to v49
    // unchanged, as a version 1 completion; the rebuilt table still refuses
    // an empty completion answer and a decision row without its answer.
    #[test]
    fn v49_carries_completion_canaries_and_types_decision_references() {
        let conn = Connection::open_in_memory().unwrap();
        apply_through(&conn, 48).unwrap();
        conn.execute_batch(
            "INSERT INTO wake_canaries(deployment_id,instance_index,generation,incarnation,prompt,tokens_json,text,recorded_at_ms,mismatch_operation_id)
             VALUES('a',0,3,'inc','Say ready.','[1,2]','ok',7,'op-w');",
        )
        .unwrap();
        // Stop at v49: its own row shape is what this test checks (v60
        // widens the table).
        apply_through(&conn, 49).unwrap();
        apply_through(&conn, 49).unwrap();
        let row: (String, String, Option<String>, String, Option<f64>) = conn
            .query_row(
                "SELECT incarnation||'|'||prompt||'|'||tokens_json||'|'||text||'|'||recorded_at_ms,
                        kind||'|'||probe_version,mismatch_operation_id,coalesce(decision_json,''),tolerance
                   FROM wake_canaries WHERE deployment_id='a' AND instance_index=0 AND generation=3",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .unwrap();
        assert_eq!(
            row,
            (
                "inc|Say ready.|[1,2]|ok|7".into(),
                "completion|1".into(),
                Some("op-w".into()),
                String::new(),
                None
            )
        );
        assert!(conn
            .execute_batch(
                "INSERT INTO wake_canaries VALUES('a',0,4,'i','p','[]','',1,NULL,'completion',1,NULL,NULL);"
            )
            .is_err());
        assert!(conn
            .execute_batch(
                "INSERT INTO wake_canaries VALUES('a',0,4,'i','decision/v1','[]','',1,NULL,'decision',1,NULL,0.05);"
            )
            .is_err());
        conn.execute_batch(
            "INSERT INTO wake_canaries VALUES('a',0,4,'i','decision/v1','[]','',1,NULL,'decision',1,'{}',0.05);",
        )
        .unwrap();
    }

    // T47, T20 (ADR 0036 §6): completion and decision references of a v59
    // store are carried to v60 unchanged with no vector; the rebuilt table
    // accepts an embedding reference only with its tolerance and a vector of
    // four bytes per dimension.
    #[test]
    fn v60_carries_canaries_and_types_embedding_references() {
        let conn = Connection::open_in_memory().unwrap();
        apply_through(&conn, 59).unwrap();
        conn.execute_batch(
            "INSERT INTO wake_canaries VALUES('a',0,3,'inc','Say ready.','[1,2]','ok',7,'op-w','completion',1,NULL,NULL);
             INSERT INTO wake_canaries VALUES('a',1,3,'inc','decision/v1','[]','',8,NULL,'decision',1,'{}',0.05);",
        )
        .unwrap();
        apply_through(&conn, 60).unwrap();
        apply_through(&conn, 60).unwrap();
        let rows: Vec<String> = conn
            .prepare(
                "SELECT kind||'|'||prompt||'|'||tokens_json||'|'||text||'|'||recorded_at_ms||'|'||coalesce(mismatch_operation_id,'')
                        ||'|'||coalesce(decision_json,'')||'|'||coalesce(tolerance,'')||'|'||coalesce(dimension,'')||'|'||coalesce(hex(vector),'')
                   FROM wake_canaries ORDER BY instance_index",
            )
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(
            rows,
            vec![
                "completion|Say ready.|[1,2]|ok|7|op-w||||".to_string(),
                "decision|decision/v1|[]||8||{}|0.05||".to_string(),
            ]
        );
        let insert = |values: &str| {
            conn.execute_batch(&format!("INSERT INTO wake_canaries VALUES({values});"))
        };
        // A vector of the wrong length, no vector, no tolerance, or a
        // decision answer: refused.
        assert!(insert(
            "'a',2,3,'i','embedding/v1','[]','',1,NULL,'embedding',1,NULL,0.02,2,x'0000803f'"
        )
        .is_err());
        assert!(
            insert("'a',2,3,'i','embedding/v1','[]','',1,NULL,'embedding',1,NULL,0.02,1,NULL")
                .is_err()
        );
        assert!(insert(
            "'a',2,3,'i','embedding/v1','[]','',1,NULL,'embedding',1,NULL,NULL,1,x'0000803f'"
        )
        .is_err());
        assert!(insert(
            "'a',2,3,'i','embedding/v1','[]','',1,NULL,'embedding',1,'{}',0.02,1,x'0000803f'"
        )
        .is_err());
        // A completion row may not carry a vector.
        assert!(
            insert("'a',2,3,'i','p','[1]','',1,NULL,'completion',1,NULL,NULL,1,x'0000803f'")
                .is_err()
        );
        insert("'a',2,3,'i','embedding/v1','[]','',1,NULL,'embedding',1,NULL,0.02,1,x'0000803f'")
            .unwrap();
    }

    // T20 T33 T45 T47 T48 (ADR 0040 §§4, 5, 7, ADR 0036 §§5, 6,
    // ADR 0034 §§3a, 4, ADR 0037 §7): a v58 store upgrades through v59
    // (browser auth), v60 (embeddings canary), v61 (LMCache pool basis and
    // certification) and v62 (engine tracing) in that order, in one open:
    // its canaries carry no vector, its LMCache rows read an unknown pool
    // basis and a certified run, and the new tables exist, empty.
    #[test]
    fn a_v58_store_upgrades_through_v62() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("PRAGMA foreign_keys=OFF;").unwrap();
        apply_through(&conn, 58).unwrap();
        conn.execute_batch(
            "INSERT INTO wake_canaries VALUES('a',0,3,'inc','Say ready.','[1,2]','ok',7,'op-w','completion',1,NULL,NULL);
             INSERT INTO launch_lmcache(binding_id,deployment_id,instance_index,generation,revision,host_id,mode,planned,planned_reason)
               VALUES('b','a',0,1,1,'h','auto','off','disabled');",
        )
        .unwrap();
        apply_through(&conn, 62).unwrap();
        let versions: Vec<i64> = conn
            .prepare("SELECT version FROM schema_migrations WHERE version > 58 ORDER BY version")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(versions, [59, 60, 61, 62]);
        let canary: (Option<i64>, Option<Vec<u8>>) = conn
            .query_row("SELECT dimension, vector FROM wake_canaries", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .unwrap();
        assert_eq!(canary, (None, None));
        let lmcache: (Option<String>, Option<String>) = conn
            .query_row(
                "SELECT pool_source, uncertified FROM launch_lmcache",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(lmcache, (None, None));
        let traced: i64 = conn
            .query_row("SELECT count(*) FROM launch_engine_tracing", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(traced, 0);
        for table in ["ui_signin_links", "ui_sessions"] {
            let count: i64 = conn
                .query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r.get(0))
                .unwrap();
            assert_eq!(count, 0);
        }
        conn.execute(
            "INSERT INTO launch_engine_tracing(binding_id,state,reason) VALUES('b','off','engine_unsupported')",
            [],
        )
        .unwrap();
    }

    // T50: ADR 0041 §4: v63 preserves every v62 reference byte-for-byte,
    // including mismatch markers, while admitting only the extraction payload
    // shape and keeping the existing kinds' constraints and primary-key index.
    #[test]
    fn v63_preserves_all_canary_kinds_and_types_extraction_payloads() {
        let conn = Connection::open_in_memory().unwrap();
        apply_through(&conn, 62).unwrap();
        conn.execute_batch(
            "INSERT INTO wake_canaries VALUES('a',0,3,'chat','Say ready.','[1,2]','ok',7,'op-w','completion',1,NULL,NULL,NULL,NULL);
             INSERT INTO wake_canaries VALUES('a',1,4,'decision','decision/v1','[]','',8,'op-d','decision',1,'{\"choice\":\"yes\",\"probabilities\":[[\"yes\",1.0]]}',0.05,NULL,NULL);
             INSERT INTO wake_canaries VALUES('a',2,5,'embedding','embedding/v1','[]','',9,'op-e','embedding',1,NULL,0.02,1,x'0000803f');",
        )
        .unwrap();
        let old_rows = || {
            conn.prepare(
                "SELECT json_array(deployment_id,instance_index,generation,incarnation,prompt,tokens_json,text,
                        recorded_at_ms,mismatch_operation_id,kind,probe_version,decision_json,tolerance,dimension,hex(vector))
                   FROM wake_canaries WHERE instance_index<3 ORDER BY instance_index",
            )
            .unwrap()
            .query_map([], |r| r.get::<_, String>(0))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap()
        };
        let before = old_rows();
        apply(&conn).unwrap();
        apply(&conn).unwrap();
        assert_eq!(old_rows(), before);
        let null_payloads: i64 = conn
            .query_row(
                "SELECT count(*) FROM wake_canaries WHERE declared_field_types_json IS NULL AND answers_json IS NULL",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(null_payloads, 3);
        let primary_key: Vec<String> = conn
            .prepare("SELECT name FROM pragma_table_info('wake_canaries') WHERE pk>0 ORDER BY pk")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(
            primary_key,
            ["deployment_id", "instance_index", "generation"]
        );
        let unique_indexes: i64 = conn
            .query_row(
                "SELECT count(*) FROM pragma_index_list('wake_canaries') WHERE origin='pk' AND \"unique\"=1",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(unique_indexes, 1);
        let insert = |kind: &str, payload: &str| {
            conn.execute_batch(&format!(
                "INSERT INTO wake_canaries VALUES('a',3,6,'extract','extraction/v1','[]','',10,NULL,'{kind}',1,{payload});"
            ))
        };
        for payload in [
            "NULL,NULL,NULL,NULL,NULL,'{}'",
            "NULL,NULL,NULL,NULL,'[]','{\"amount_paid\":{\"type\":\"number\"}}'",
            "NULL,NULL,NULL,NULL,'[\"number\"]',NULL",
            "NULL,NULL,NULL,NULL,'[\"number\"]','{}'",
            "NULL,NULL,NULL,NULL,'[\"number\"]','[]'",
            "NULL,NULL,NULL,NULL,'[\"number\"]','broken'",
            "'{}',NULL,NULL,NULL,'[\"number\"]','{\"amount_paid\":{\"type\":\"number\"}}'",
            "NULL,0.05,NULL,NULL,'[\"number\"]','{\"amount_paid\":{\"type\":\"number\"}}'",
            "NULL,NULL,1,x'0000803f','[\"number\"]','{\"amount_paid\":{\"type\":\"number\"}}'",
        ] {
            assert!(insert("extraction", payload).is_err(), "{payload}");
        }
        // Extraction columns must be absent on every old kind.
        for kind in ["completion", "decision", "embedding"] {
            assert!(conn
                .execute(
                    "UPDATE wake_canaries SET declared_field_types_json='[\"number\"]',
                            answers_json='{\"amount_paid\":{\"type\":\"number\"}}' WHERE kind=?1",
                    [kind],
                )
                .is_err());
        }
        insert(
            "extraction",
            "NULL,NULL,NULL,NULL,'[\"number\"]','{\"amount_paid\":{\"type\":\"number\"}}'",
        )
        .unwrap();
        // The original kind and common-column checks still apply after rebuild.
        for sql in [
            "UPDATE wake_canaries SET tokens_json='[]',text='' WHERE kind='completion'",
            "UPDATE wake_canaries SET decision_json=NULL WHERE kind='decision'",
            "UPDATE wake_canaries SET vector=x'00' WHERE kind='embedding'",
            "UPDATE wake_canaries SET tolerance=NULL WHERE kind='embedding'",
            "UPDATE wake_canaries SET probe_version=0 WHERE kind='extraction'",
            "UPDATE wake_canaries SET instance_index=-1 WHERE kind='extraction'",
            "UPDATE wake_canaries SET recorded_at_ms=-1 WHERE kind='extraction'",
            "UPDATE wake_canaries SET kind='other' WHERE kind='extraction'",
            "INSERT INTO wake_canaries SELECT * FROM wake_canaries WHERE kind='extraction'",
        ] {
            assert!(conn.execute_batch(sql).is_err(), "{sql}");
        }
    }

    /// v50 (SPEC §17, owner decision 2026-10-18): a v49 store gains the two
    /// history indexes the router's serving-instance read searches, keeping
    /// its rows, and the lookups by binding and by operation use them.
    // T33
    #[test]
    fn v50_indexes_the_history_the_instance_read_searches() {
        let conn = Connection::open_in_memory().unwrap();
        apply_through(&conn, 49).unwrap();
        let indexes = |conn: &Connection| -> Vec<String> {
            conn.prepare(
                "SELECT name FROM sqlite_master WHERE type='index'
                 AND name IN ('lifecycle_steps_binding','journal_entries_operation') ORDER BY name",
            )
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
        };
        assert!(indexes(&conn).is_empty());
        conn.execute_batch(
            "INSERT INTO journal_entries(id,host_id,operation_id,state,evidence)
             VALUES('j','h','op','running','{}');",
        )
        .unwrap();
        apply(&conn).unwrap();
        apply(&conn).unwrap();
        assert_eq!(
            indexes(&conn),
            ["journal_entries_operation", "lifecycle_steps_binding"]
        );
        let kept: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM journal_entries WHERE id='j'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(kept, 1);
        let plan = |sql: &str| -> String {
            conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
                .unwrap()
                .query_map([], |r| r.get::<_, String>(3))
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap()
                .join("; ")
        };
        let steps = plan("SELECT id FROM lifecycle_steps WHERE binding_id='b'");
        assert!(steps.contains("lifecycle_steps_binding"), "{steps}");
        let journal = plan("SELECT 1 FROM journal_entries WHERE operation_id='op'");
        assert!(journal.contains("journal_entries_operation"), "{journal}");
    }
}
