//! ADR 0046 P4 / T61 store coverage; not native-engine qualification.
use capyctl_store::desktop_grants::{DesktopGrant, DesktopScope};
use capyctl_store::{migrations, Store};
use sha2::{Digest, Sha256};

const ADMIN_A: [u8; 32] = [0xa0; 32];
const ADMIN_B: [u8; 32] = [0xb0; 32];

fn issue(store: &Store, byte: u8, name: &str) -> DesktopGrant {
    store
        .issue_desktop_grant(&[byte; 32], &ADMIN_A, name, DesktopScope::Read, 100)
        .unwrap()
}

#[test]
fn t61_migrates_immediately_prior_schema_without_grants() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.db");
    // Use the real runner, including its data migrations, to build v67.
    let conn = rusqlite::Connection::open(&path).unwrap();
    migrations::apply(&conn).unwrap();
    conn.execute_batch(
        "DROP TABLE desktop_grants; DELETE FROM schema_migrations WHERE version = 68",
    )
    .unwrap();
    drop(conn);
    let store = Store::open(&path).unwrap();
    assert!(store.desktop_grants().unwrap().is_empty());
    store
        .issue_desktop_grant(&[1; 32], &ADMIN_A, "desktop", DesktopScope::Manage, 100)
        .unwrap();
    drop(store);
    assert_eq!(
        Store::open(&path).unwrap().desktop_grants().unwrap()[0].scope,
        DesktopScope::Manage
    );
}

// T61: never reinterpret the old desktop preview as an installer store.
#[test]
fn t61_preview_grants_at_v67_are_refused_before_migration() {
    let conn = rusqlite::Connection::open_in_memory().unwrap();
    for (index, sql) in migrations::MIGRATIONS[..66].iter().enumerate() {
        conn.execute_batch(sql).unwrap();
        conn.execute(
            "INSERT INTO schema_migrations(version) VALUES(?1)",
            [index as i64 + 1],
        )
        .unwrap();
    }
    conn.execute_batch(migrations::MIGRATIONS[67]).unwrap();
    conn.execute_batch("INSERT INTO schema_migrations(version) VALUES(67)")
        .unwrap();
    let metadata = migrations::schema_metadata(&conn).unwrap();
    for result in [
        migrations::check_compatibility(metadata),
        migrations::apply(&conn),
    ] {
        assert!(matches!(
            result,
            Err(capyctl_store::StoreError::IncompatiblePrereleaseSchema {
                found: 67,
                reason: migrations::IncompatibleLineage::DesktopPreview,
            })
        ));
    }
    assert_eq!(migrations::schema_metadata(&conn).unwrap().stamp, 67);
}

#[test]
fn t61_only_digest_is_persisted_and_public_list_has_only_safe_metadata() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.db");
    let store = Store::open(&path).unwrap();
    let token = format!("desktop_{}", "ab".repeat(32));
    let digest: [u8; 32] = Sha256::digest(token.as_bytes()).into();
    let grant = store
        .issue_desktop_grant(&digest, &ADMIN_A, "my desktop", DesktopScope::Operate, 100)
        .unwrap();
    assert!(ulid::Ulid::from_string(&grant.id).is_ok());
    assert_eq!(
        store.desktop_grant_digests().unwrap(),
        vec![(digest, grant.clone())]
    );
    let public = serde_json::to_value(store.desktop_grants().unwrap()).unwrap();
    assert_eq!(
        public,
        serde_json::json!([{
            "id": grant.id, "name": "my desktop", "scope": "operate",
            "created_at_ms": 100, "last_used_at_ms": null
        }])
    );
    let conn = rusqlite::Connection::open(&path).unwrap();
    let stored: Vec<u8> = conn
        .query_row("SELECT token_digest FROM desktop_grants", [], |r| r.get(0))
        .unwrap();
    assert_eq!(stored, digest);
    let mut columns = conn.prepare("PRAGMA table_info(desktop_grants)").unwrap();
    let columns = columns
        .query_map([], |r| r.get::<_, String>(1))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(
        columns,
        [
            "grant_id",
            "token_digest",
            "admin_fingerprint",
            "name",
            "scope",
            "created_at_ms",
            "last_used_at_ms"
        ]
    );
    assert!(!public.to_string().contains(&token));
}

#[test]
fn t61_names_and_digests_are_unique_and_labels_are_bounded_plain_text() {
    let store = Store::open_in_memory().unwrap();
    let grant = issue(&store, 1, "desktop");
    assert!(store
        .issue_desktop_grant(&[2; 32], &ADMIN_A, "desktop", DesktopScope::Read, 100)
        .is_err());
    assert!(store
        .issue_desktop_grant(&[1; 32], &ADMIN_A, "other", DesktopScope::Read, 100)
        .is_err());
    for name in [
        "",
        "  ",
        ".",
        "..",
        "line\nbreak",
        "nul\0label",
        "control\u{85}",
        &"a".repeat(129),
        &grant.id,
        &grant.id.to_lowercase(),
    ] {
        assert!(store
            .issue_desktop_grant(&[3; 32], &ADMIN_A, name, DesktopScope::Read, 100)
            .is_err());
    }
    issue(&store, 4, &"é".repeat(128));
}

#[test]
fn t61_revoke_by_name_id_and_all() {
    let store = Store::open_in_memory().unwrap();
    let first = issue(&store, 1, "first");
    issue(&store, 2, "second");
    assert!(store.revoke_desktop_grant(&first.id).unwrap());
    assert!(!store.revoke_desktop_grant(&first.id).unwrap());
    assert!(store.revoke_desktop_grant("second").unwrap());
    assert!(!store.revoke_desktop_grant("missing").unwrap());
    issue(&store, 3, "third");
    issue(&store, 4, "fourth");
    assert_eq!(store.revoke_all_desktop_grants().unwrap(), 2);
    assert_eq!(store.revoke_all_desktop_grants().unwrap(), 0);
    assert!(store.desktop_grant_digests().unwrap().is_empty());
}

#[test]
fn t61_rotation_removes_only_other_admins_grants() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.db");
    let store = Store::open(&path).unwrap();
    issue(&store, 1, "first");
    let retained = store
        .issue_desktop_grant(&[2; 32], &ADMIN_B, "second", DesktopScope::Read, 100)
        .unwrap();
    drop(store);
    let store = Store::open(&path).unwrap();
    assert_eq!(store.sweep_desktop_grants(&ADMIN_B).unwrap(), 1);
    assert_eq!(store.sweep_desktop_grants(&ADMIN_B).unwrap(), 0);
    assert_eq!(store.desktop_grants().unwrap(), vec![retained]);
}

#[test]
fn t61_last_used_is_nullable_and_written_at_most_once_per_minute() {
    let store = Store::open_in_memory().unwrap();
    let grant = issue(&store, 1, "desktop");
    assert_eq!(grant.last_used_at_ms, None);
    for (now, expected) in [
        (100, 100),
        (101, 100),
        (60_099, 100),
        (60_100, 60_100),
        (99, 60_100),
    ] {
        store.record_desktop_grant_used(&grant.id, now).unwrap();
        assert_eq!(
            store.desktop_grants().unwrap()[0].last_used_at_ms,
            Some(expected)
        );
    }
    store.revoke_desktop_grant(&grant.id).unwrap();
    store.record_desktop_grant_used(&grant.id, 120_100).unwrap();
    assert!(store.desktop_grants().unwrap().is_empty());
}

#[test]
fn t61_independent_and_reinitialized_stores_start_without_grants() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.db");
    let store = Store::open(&path).unwrap();
    issue(&store, 1, "desktop");
    assert!(Store::open_in_memory()
        .unwrap()
        .desktop_grant_digests()
        .unwrap()
        .is_empty());
    drop(store);
    std::fs::remove_file(&path).unwrap();
    assert!(Store::open(&path)
        .unwrap()
        .desktop_grant_digests()
        .unwrap()
        .is_empty());
}

#[test]
fn t61_sql_constraints_reject_malformed_credentials_and_metadata() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.db");
    let _store = Store::open(&path).unwrap();
    let conn = rusqlite::Connection::open(&path).unwrap();
    for (digest, fingerprint, name, scope, created, used) in [
        (vec![1_u8; 31], vec![2_u8; 32], "desktop", "read", 0, None),
        (vec![1; 32], vec![2; 31], "desktop", "read", 0, None),
        (vec![1; 32], vec![2; 32], "", "read", 0, None),
        (vec![1; 32], vec![2; 32], ".", "read", 0, None),
        (vec![1; 32], vec![2; 32], "..", "read", 0, None),
        (vec![1; 32], vec![2; 32], "line\nbreak", "read", 0, None),
        (vec![1; 32], vec![2; 32], "control\u{85}", "read", 0, None),
        (
            vec![1; 32],
            vec![2; 32],
            "01M5E0M1C4VQT1DXDZNMJ75NRN",
            "read",
            0,
            None,
        ),
        (vec![1; 32], vec![2; 32], "desktop", "admin", 0, None),
        (vec![1; 32], vec![2; 32], "desktop", "read", -1, None),
        (vec![1; 32], vec![2; 32], "desktop", "read", 0, Some(-1)),
    ] {
        assert!(conn
            .execute(
                "INSERT INTO desktop_grants VALUES(?1,?2,?3,?4,?5,?6,?7)",
                rusqlite::params![
                    ulid::Ulid::new().to_string(),
                    digest,
                    fingerprint,
                    name,
                    scope,
                    created,
                    used
                ],
            )
            .is_err());
    }
}

// T61 / ADR 0046: all scopes retain their wire spelling and survive reopen.
#[test]
fn t61_all_three_scopes_round_trip_storage_and_serialization() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.db");
    let store = Store::open(&path).unwrap();
    for (index, (name, scope)) in [
        ("read", DesktopScope::Read),
        ("operate", DesktopScope::Operate),
        ("manage", DesktopScope::Manage),
    ]
    .into_iter()
    .enumerate()
    {
        assert_eq!(serde_json::to_value(scope).unwrap(), name);
        assert_eq!(
            serde_json::from_value::<DesktopScope>(serde_json::json!(name)).unwrap(),
            scope
        );
        store
            .issue_desktop_grant(&[index as u8; 32], &ADMIN_A, name, scope, index as i64)
            .unwrap();
    }
    assert!(serde_json::from_value::<DesktopScope>(serde_json::json!("admin")).is_err());
    drop(store);
    let store = Store::open(&path).unwrap();
    let scopes: Vec<_> = store
        .desktop_grants()
        .unwrap()
        .into_iter()
        .map(|grant| grant.scope)
        .collect();
    assert_eq!(
        scopes,
        [
            DesktopScope::Read,
            DesktopScope::Operate,
            DesktopScope::Manage
        ]
    );
}

// T61 / ADR 0046: a colliding stamp or older CHECK is refused before writes.
#[test]
fn t61_same_number_missing_or_incompatible_grant_schema_fails_closed() {
    for missing in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.db");
        drop(Store::open(&path).unwrap());
        let conn = rusqlite::Connection::open(&path).unwrap();
        let schema: String = conn
            .query_row(
                "SELECT sql FROM sqlite_master WHERE name='desktop_grants'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        conn.execute_batch("DROP TABLE desktop_grants").unwrap();
        if !missing {
            conn.execute_batch(&schema.replace(",'manage'", ""))
                .unwrap();
        }
        let metadata = migrations::schema_metadata(&conn).unwrap();
        for result in [
            migrations::check_compatibility(metadata),
            migrations::apply(&conn),
        ] {
            assert!(matches!(
                result,
                Err(capyctl_store::StoreError::IncompatiblePrereleaseSchema {
                    found: 68,
                    reason: migrations::IncompatibleLineage::DesktopGrantsSchema,
                })
            ));
        }
        let version: i64 = conn
            .query_row("SELECT MAX(version) FROM schema_migrations", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(version, 68);
        let present: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name='desktop_grants')",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(present, !missing);
    }
}
