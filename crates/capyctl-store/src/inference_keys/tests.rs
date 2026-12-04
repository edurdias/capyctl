use super::*;
const ADMIN: Actor = Actor::Administrator;

// T62 T02: from the released 0.2.2 store, including both sides of the
// import commit. A failed insert cannot permanently consume the import.
#[test]
fn released_upgrade_imports_atomically_and_never_resurrects() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("db");
    let conn = Connection::open(&path).unwrap();
    crate::migrations::apply_through(&conn, 66).unwrap();
    drop(conn);
    let store = Store::open(&path).unwrap();
    store.conn.execute_batch("CREATE TRIGGER simulate_failure BEFORE INSERT ON inference_keys BEGIN SELECT RAISE(ABORT,'failure'); END;").unwrap();
    let old = "0".repeat(64);
    assert!(InferenceKeys::open(&store, fingerprint(&old), 1).is_err());
    store
        .conn
        .execute_batch("DROP TRIGGER simulate_failure")
        .unwrap();
    let keys = InferenceKeys::open(&store, fingerprint(&old), 2).unwrap();
    let default = keys.list().unwrap().pop().unwrap();
    assert_eq!(default.name, "default");
    assert!(keys.accepts(&old));
    let keys = InferenceKeys::open(&store, fingerprint(&old), 3).unwrap();
    assert_eq!(keys.list().unwrap(), vec![default.clone()]);
    keys.create(&store, "notebook", fingerprint("new"), 4, ADMIN)
        .unwrap();
    keys.revoke(&store, &default.id, 5, ADMIN).unwrap();
    drop(store);
    let store = Store::open(&path).unwrap();
    let keys = InferenceKeys::open(&store, fingerprint(&old), 6).unwrap();
    assert!(!keys.accepts(&old));
    assert!(keys.accepts("new"));
    assert_eq!(
        keys.revoke(&store, "notebook", 7, ADMIN),
        Err(Refusal::Last)
    );
    let replacement = keys
        .create(&store, "default", fingerprint("replacement"), 8, ADMIN)
        .unwrap();
    assert_ne!(default.id, replacement.id);
    assert_eq!(
        keys.revoke(&store, &default.id, 9, ADMIN),
        Err(Refusal::NotFound)
    );
    assert!(keys.accepts("replacement"));
}

// T63 T03 T37: names and slots apply to active keys, not historical rows.
#[test]
fn names_limits_hash_only_and_audit() {
    let store = Store::open_in_memory().unwrap();
    let keys = InferenceKeys::open(&store, fingerprint("shared"), 0).unwrap();
    for bad in [
        "",
        "-a",
        "_a",
        ".a",
        "A",
        "a b",
        "a/b",
        "é",
        "ik_client",
        &"x".repeat(33),
    ] {
        assert_eq!(
            keys.create(&store, bad, fingerprint("unused"), 0, ADMIN),
            Err(Refusal::InvalidName)
        );
    }
    let name = format!("7.a-b_{}", "x".repeat(26));
    let secret = format!("inference_{}", "e".repeat(64));
    let key = keys
        .create(
            &store,
            &name,
            fingerprint(&secret),
            1,
            Actor::BrowserSession,
        )
        .unwrap();
    assert_eq!(
        keys.create(&store, &name, fingerprint("other"), 2, ADMIN),
        Err(Refusal::Duplicate)
    );
    for i in 2..MAX_KEYS {
        keys.create(
            &store,
            &format!("k{i}"),
            fingerprint(&i.to_string()),
            i as i64,
            ADMIN,
        )
        .unwrap();
    }
    assert_eq!(
        keys.create(&store, "more", fingerprint("more"), 100, ADMIN),
        Err(Refusal::Limit)
    );
    keys.revoke(&store, &name, 101, ADMIN).unwrap();
    keys.create(&store, &name, fingerprint("replacement"), 102, ADMIN)
        .unwrap();
    assert!(!keys.accepts(&secret));
    let stored: (Fingerprint, i64) = store
        .conn
        .query_row(
            "SELECT fingerprint,revoked_at_ms FROM inference_keys WHERE id=?",
            [&key.id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(stored, (fingerprint(&secret), 101));
    let mut audit = Vec::new();
    for event in store.events_after(None, 100).unwrap().events {
        assert!(
            !event.payload_json.contains(&secret) && !event.payload_json.contains("fingerprint")
        );
        let payload: serde_json::Value = serde_json::from_str(&event.payload_json).unwrap();
        if payload["key_id"] == key.id {
            audit.push((event.kind, payload["actor"].as_str().unwrap().to_owned()));
            assert_eq!(payload["name"], name);
        }
    }
    assert_eq!(
        audit,
        [
            ("inference_key_created".into(), "browser_session".into()),
            ("inference_key_revoked".into(), "administrator".into()),
        ]
    );
    store.conn.execute_batch("CREATE TRIGGER fail_audit BEFORE INSERT ON management_events BEGIN SELECT RAISE(ABORT,'failure'); END;").unwrap();
    assert_eq!(
        keys.revoke(&store, &name, 103, ADMIN),
        Err(Refusal::Internal)
    );
    assert!(keys.accepts("replacement"));
}
