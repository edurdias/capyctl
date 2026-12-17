//! SPEC §§10, 13.3 / ADR 0050: one role-owned, hash-only key table. SQLite
//! serializes writers. Readers take only the published in-memory snapshot.
use crate::{
    events::{append_event, EventMetadata},
    Store, StoreError,
};
use rusqlite::{params, Connection, Transaction, TransactionBehavior};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::sync::RwLock;
use subtle::{Choice, ConstantTimeEq};

pub const MAX_KEYS: usize = 16;
pub type Fingerprint = [u8; 32];
pub fn fingerprint(secret: &str) -> Fingerprint {
    Sha256::digest(secret.as_bytes()).into()
}
pub fn valid_id(id: &str) -> bool {
    id.strip_prefix("ik_")
        .is_some_and(|id| id.len() == 26 && ulid::Ulid::from_string(id).is_ok())
}
pub fn valid_name(name: &str) -> bool {
    (1..=32).contains(&name.len())
        && !name.starts_with("ik_")
        && name.as_bytes()[0].is_ascii_alphanumeric()
        && name
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || b"-_.".contains(&c))
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct Key {
    pub id: String,
    pub name: String,
    pub created_at_ms: i64,
}
#[derive(Clone, Serialize)]
#[serde(tag = "actor", rename_all = "snake_case")]
pub enum Actor {
    Administrator,
    BrowserSession,
    DesktopGrant {
        grant_id: String,
        grant_name: String,
    },
}
#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Action {
    Create,
    Revoke,
}
#[derive(Debug, PartialEq, Eq)]
pub enum Refusal {
    InvalidName,
    Duplicate,
    Limit,
    NotFound,
    Last,
    Internal,
}
impl From<rusqlite::Error> for Refusal {
    fn from(_: rusqlite::Error) -> Self {
        Self::Internal
    }
}

type Entries = Vec<(Key, Fingerprint)>;
pub struct InferenceKeys(RwLock<Entries>);
impl InferenceKeys {
    /// Called under exclusive ownership, after credentials exist and before
    /// serving. Neither side of a crash can leave the marker without the row.
    pub fn open(store: &Store, initial: Fingerprint, now: i64) -> Result<Self, StoreError> {
        let tx = Transaction::new_unchecked(&store.conn, TransactionBehavior::Immediate)?;
        if tx.execute(
            "INSERT OR IGNORE INTO inference_default_import VALUES(1)",
            [],
        )? == 1
        {
            insert(&tx, "default", initial, now)?;
        }
        let active = entries(&tx)?;
        if active.is_empty() || active.len() > MAX_KEYS {
            return Err(StoreError::Conflict);
        }
        tx.commit()?;
        Ok(Self(RwLock::new(active)))
    }

    pub fn accepts(&self, secret: &str) -> bool {
        self.contains_fingerprint(&fingerprint(secret))
    }

    /// ADR 0053 §3: constant-time lookup returning the owning key ID for a
    /// valid secret, without early return on match.
    pub fn identify(&self, secret: &str) -> Option<String> {
        let presented = fingerprint(secret);
        let Ok(entries) = self.0.read() else {
            return None;
        };
        let mut matched_idx: Option<usize> = None;
        for (idx, (_, active)) in entries.iter().enumerate() {
            if bool::from(active.ct_eq(&presented)) {
                matched_idx = Some(idx);
            }
        }
        std::hint::black_box([0u8; 32].ct_eq(&presented));
        matched_idx.map(|idx| entries[idx].0.id.clone())
    }
    pub fn contains_fingerprint(&self, presented: &Fingerprint) -> bool {
        let Ok(entries) = self.0.read() else {
            return false;
        };
        // No early return on a match. A missing key also performs a dummy
        // comparison, whose result cannot authorize the all-zero fingerprint.
        let mut matched = Choice::from(0);
        for (_, active) in entries.iter() {
            matched |= active.ct_eq(presented);
        }
        std::hint::black_box([0u8; 32].ct_eq(presented));
        bool::from(matched)
    }
    pub fn list(&self) -> Result<Vec<Key>, Refusal> {
        Ok(self
            .0
            .read()
            .map_err(|_| Refusal::Internal)?
            .iter()
            .map(|(k, _)| k.clone())
            .collect())
    }
    pub fn create(
        &self,
        store: &Store,
        name: &str,
        digest: Fingerprint,
        now: i64,
        actor: Actor,
    ) -> Result<Key, Refusal> {
        if !valid_name(name) {
            return Err(Refusal::InvalidName);
        }
        let tx = Transaction::new_unchecked(&store.conn, TransactionBehavior::Immediate)?;
        {
            let keys = self.0.read().map_err(|_| Refusal::Internal)?;
            if keys.iter().any(|(k, _)| k.name == name) {
                return Err(Refusal::Duplicate);
            }
            if keys.len() >= MAX_KEYS {
                return Err(Refusal::Limit);
            }
        }
        let key = insert(&tx, name, digest, now)?;
        self.publish(tx, &key, Action::Create, actor)?;
        Ok(key)
    }
    pub fn revoke(
        &self,
        store: &Store,
        selector: &str,
        now: i64,
        actor: Actor,
    ) -> Result<Key, Refusal> {
        let tx = Transaction::new_unchecked(&store.conn, TransactionBehavior::Immediate)?;
        let key = {
            let keys = self.0.read().map_err(|_| Refusal::Internal)?;
            let (key, _) = keys
                .iter()
                .find(|(key, _)| key.id == selector || key.name == selector)
                .ok_or(Refusal::NotFound)?;
            if keys.len() == 1 {
                return Err(Refusal::Last);
            }
            key.clone()
        };
        tx.execute(
            "UPDATE inference_keys SET revoked_at_ms=? WHERE id=?",
            params![now, key.id],
        )?;
        self.publish(tx, &key, Action::Revoke, actor)?;
        Ok(key)
    }
    fn publish(
        &self,
        tx: Transaction<'_>,
        key: &Key,
        action: Action,
        actor: Actor,
    ) -> Result<(), Refusal> {
        append_event(
            &tx,
            &EventMetadata::InferenceKeyChanged {
                key_id: key.id.clone(),
                name: key.name.clone(),
                action,
                actor,
            },
        )
        .map_err(|_| Refusal::Internal)?;
        let next = entries(&tx)?;
        // The owner serializes management writes. Inference readers never
        // wait for disk; the request only succeeds after publishing the swap.
        tx.commit()?;
        *self.0.write().map_err(|_| Refusal::Internal)? = next;
        Ok(())
    }
}
fn insert(
    tx: &Transaction<'_>,
    name: &str,
    digest: Fingerprint,
    now: i64,
) -> rusqlite::Result<Key> {
    let id = format!("ik_{}", ulid::Ulid::new());
    tx.execute(
        "INSERT INTO inference_keys(id,name,fingerprint,created_at_ms) VALUES(?,?,?,?)",
        params![id, name, digest, now],
    )?;
    Ok(Key {
        id,
        name: name.into(),
        created_at_ms: now,
    })
}
fn entries(conn: &Connection) -> rusqlite::Result<Entries> {
    let mut q = conn.prepare("SELECT id,name,created_at_ms,fingerprint FROM inference_keys WHERE revoked_at_ms IS NULL ORDER BY created_at_ms,id")?;
    let entries = q
        .query_map([], |r| {
            Ok((
                Key {
                    id: r.get(0)?,
                    name: r.get(1)?,
                    created_at_ms: r.get(2)?,
                },
                r.get(3)?,
            ))
        })?
        .collect();
    entries
}

#[cfg(test)]
mod tests;
