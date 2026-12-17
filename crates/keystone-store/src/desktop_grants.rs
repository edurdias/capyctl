//! ADR 0046 P4 / T61: local desktop grants. Only token digests enter the store.
use crate::ui_sessions::{Digest, LAST_SEEN_INTERVAL_MS};
use crate::{Store, StoreError};
use rusqlite::{params, OptionalExtension};
use serde::{Deserialize, Serialize};

pub const DESKTOP_GRANT_NAME_MAX: usize = 128;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DesktopScope {
    Read,
    Operate,
    /// ADRs 0046 and 0050: operate plus deployment deletion and inference key management.
    Manage,
}

impl DesktopScope {
    fn as_str(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Operate => "operate",
            Self::Manage => "manage",
        }
    }
}

/// Safe public metadata: no token, digest or admin fingerprint.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct DesktopGrant {
    pub id: String,
    pub name: String,
    pub scope: DesktopScope,
    pub created_at_ms: i64,
    pub last_used_at_ms: Option<i64>,
}

// ADR 0046 / T61: migration 68 stores digests, never bearer tokens.
pub(crate) const SCHEMA: &str = r#"
CREATE TABLE desktop_grants(
  grant_id TEXT PRIMARY KEY NOT NULL CHECK(length(grant_id)=26),
  token_digest BLOB NOT NULL UNIQUE CHECK(typeof(token_digest)='blob' AND length(token_digest)=32),
  admin_fingerprint BLOB NOT NULL CHECK(typeof(admin_fingerprint)='blob' AND length(admin_fingerprint)=32),
  name TEXT NOT NULL UNIQUE CHECK(length(name) BETWEEN 1 AND 128 AND trim(name)<>''
    AND name NOT IN ('.','..')
    AND instr(name,char(0))=0 AND name NOT GLOB ('*[' || char(1) || '-' || char(31) || char(127) || '-' || char(159) || ']*')
    AND NOT (length(name)=26 AND upper(name) NOT GLOB '*[^0123456789ABCDEFGHJKMNPQRSTVWXYZ]*')),
  scope TEXT NOT NULL CHECK(scope IN ('read','operate','manage')),
  created_at_ms INTEGER NOT NULL CHECK(created_at_ms>=0),
  last_used_at_ms INTEGER CHECK(last_used_at_ms>=0)
);
"#;

/// ADR 0046 / T61: acceptance and its actor link are one commit, not a
/// best-effort audit after the effect. A receipt may join an older operation.
pub(crate) fn record_operation_actor(
    tx: &rusqlite::Transaction<'_>,
    principal: &str,
    operation: &str,
) -> Result<(), crate::lifecycle::LifecycleError> {
    use crate::events::{append_event, EventMetadata, EventOperationId};
    use crate::lifecycle::LifecycleError;
    let Some(grant) = principal.strip_prefix("desktop:") else {
        return Ok(());
    };
    if !grant
        .parse::<ulid::Ulid>()
        .is_ok_and(|id| id.to_string() == grant)
    {
        return Err(LifecycleError::CorruptStoredData);
    }
    let operation_id = operation
        .parse()
        .map(EventOperationId::generated)
        .map_err(|_| LifecycleError::CorruptStoredData)?;
    let deployment: String = tx.query_row(
        "SELECT deployment_id FROM operations WHERE id=?1",
        [operation],
        |row| row.get(0),
    )?;
    let deployment_id = deployment
        .parse()
        .map(EventOperationId::generated)
        .map_err(|_| LifecycleError::CorruptStoredData)?;
    append_event(
        tx,
        &EventMetadata::OperationCommandAccepted {
            principal_id: principal.into(),
            operation_id,
            deployment_id,
        },
    )
    .map(|_| ())
    .map_err(|error| match error {
        crate::events::EventWriteError::Sql(error) => LifecycleError::Sql(error),
        _ => LifecycleError::CorruptStoredData,
    })
}

impl Store {
    /// ADR 0046 / T61: retries without a deadline reuse the ordinary receipt's
    /// deadline. The acceptor still checks its request hash, revision and key.
    pub fn desktop_action_deadline(
        &self,
        principal: &str,
        deployment: &str,
        instance: Option<u32>,
        key: &str,
    ) -> Result<Option<i64>, StoreError> {
        let scope = match instance {
            Some(index) => {
                format!("POST:/management/v1/deployments/{deployment}/instances/{index}/actions")
            }
            None => format!("POST:/management/v1/deployments/{deployment}/actions"),
        };
        Ok(self
            .conn
            .query_row(
                "SELECT COALESCE(json_extract(response_json,'$.requested_deadline_ms'),
                             json_extract(response_json,'$.deadline_ms'))
             FROM command_receipts
             WHERE principal_id=?1 AND idempotency_key=?2
               AND command_scope IN (?3,?3||'#park',?3||'#wake')
             ORDER BY command_scope=?3 DESC LIMIT 1",
                params![principal, key, scope],
                |row| row.get(0),
            )
            .optional()?
            .flatten())
    }

    /// ADR 0046 / T61: audit before dispatch, then record the honest outcome.
    #[allow(clippy::too_many_arguments)]
    pub fn record_desktop_action(
        &self,
        grant_id: &str,
        grant_name: &str,
        deployment_id: &str,
        instance_index: Option<u32>,
        action: &str,
        key: &str,
        outcome: &str,
        operation_id: Option<&str>,
    ) -> Result<(), StoreError> {
        if !matches!(outcome, "requested" | "accepted" | "refused")
            || !matches!(action, "start" | "park" | "stop" | "delete")
            || [grant_id, deployment_id].into_iter().any(|id| {
                !id.parse::<ulid::Ulid>()
                    .is_ok_and(|parsed| parsed.to_string() == id)
            })
            || grant_name.trim().is_empty()
            || grant_name.chars().count() > DESKTOP_GRANT_NAME_MAX
            || grant_name.chars().any(char::is_control)
            || key.trim().is_empty()
            || key.len() > 256
            || keystone_config::custom::validate_build_fingerprint(key, 256, false).is_err()
            || operation_id.is_some_and(|id| {
                !id.parse::<ulid::Ulid>()
                    .is_ok_and(|parsed| parsed.to_string() == id)
            })
            || (outcome != "accepted" && operation_id.is_some())
            || (instance_index.is_some() && !matches!(action, "start" | "stop"))
        {
            return Err(StoreError::Conflict);
        }
        let tx = self.conn.unchecked_transaction()?;
        crate::events::append_event(
            &tx,
            &crate::events::EventMetadata::DesktopActionRecorded {
                grant_id: grant_id.into(),
                grant_name: grant_name.into(),
                deployment_id: deployment_id.into(),
                instance_index,
                action: action.into(),
                idempotency_key: key.into(),
                outcome: outcome.into(),
                operation_id: operation_id.map(str::to_owned),
            },
        )
        .map_err(|_| StoreError::Conflict)?;
        tx.commit()?;
        Ok(())
    }
    pub fn issue_desktop_grant(
        &self,
        digest: &Digest,
        fingerprint: &Digest,
        name: &str,
        scope: DesktopScope,
        now_ms: i64,
    ) -> Result<DesktopGrant, StoreError> {
        let id_shaped = name.len() == 26
            && name
                .bytes()
                .all(|b| b"0123456789ABCDEFGHJKMNPQRSTVWXYZ".contains(&b.to_ascii_uppercase()));
        if name.trim().is_empty()
            || matches!(name, "." | "..")
            || name.chars().count() > DESKTOP_GRANT_NAME_MAX
            || name.chars().any(char::is_control)
            || id_shaped
        {
            return Err(StoreError::Conflict);
        }
        let grant = DesktopGrant {
            id: ulid::Ulid::new().to_string(),
            name: name.to_owned(),
            scope,
            created_at_ms: now_ms,
            last_used_at_ms: None,
        };
        self.conn.execute(
            "INSERT INTO desktop_grants(grant_id,token_digest,admin_fingerprint,name,scope,created_at_ms)
             VALUES(?1,?2,?3,?4,?5,?6)",
            params![grant.id, &digest[..], &fingerprint[..], name, scope.as_str(), now_ms],
        )?;
        Ok(grant)
    }

    /// Public listing, oldest first, without authentication material.
    pub fn desktop_grants(&self) -> Result<Vec<DesktopGrant>, StoreError> {
        let mut query = self.conn.prepare(
            "SELECT grant_id,name,scope,created_at_ms,last_used_at_ms FROM desktop_grants
             ORDER BY created_at_ms,grant_id",
        )?;
        let grants = query
            .query_map([], read_grant)?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(grants)
    }

    /// Role-start verifier load. Never serialize this digest-bearing result.
    pub fn desktop_grant_digests(&self) -> Result<Vec<(Digest, DesktopGrant)>, StoreError> {
        let mut query = self.conn.prepare(
            "SELECT grant_id,name,scope,created_at_ms,last_used_at_ms,token_digest
             FROM desktop_grants ORDER BY created_at_ms,grant_id",
        )?;
        let grants = query
            .query_map([], |r| {
                let digest: Vec<u8> = r.get(5)?;
                let digest = Digest::try_from(digest.as_slice()).map_err(|_| {
                    rusqlite::Error::InvalidColumnType(
                        5,
                        "token_digest".into(),
                        rusqlite::types::Type::Blob,
                    )
                })?;
                Ok((digest, read_grant(r)?))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(grants)
    }

    pub fn sweep_desktop_grants(&self, fingerprint: &Digest) -> Result<usize, StoreError> {
        Ok(self.conn.execute(
            "DELETE FROM desktop_grants WHERE admin_fingerprint!=?1",
            [&fingerprint[..]],
        )?)
    }

    pub fn revoke_desktop_grant(&self, name_or_id: &str) -> Result<bool, StoreError> {
        Ok(self.conn.execute(
            "DELETE FROM desktop_grants WHERE grant_id=?1 OR name=?1",
            [name_or_id],
        )? == 1)
    }

    pub fn revoke_all_desktop_grants(&self) -> Result<usize, StoreError> {
        Ok(self.conn.execute("DELETE FROM desktop_grants", [])?)
    }

    /// First use is recorded immediately; subsequent writes are at most once per minute.
    pub fn record_desktop_grant_used(&self, id: &str, now_ms: i64) -> Result<(), StoreError> {
        self.conn.execute(
            "UPDATE desktop_grants SET last_used_at_ms=?2 WHERE grant_id=?1
             AND (last_used_at_ms IS NULL OR ?2-last_used_at_ms>=?3)",
            params![id, now_ms, LAST_SEEN_INTERVAL_MS],
        )?;
        Ok(())
    }
}

fn read_grant(r: &rusqlite::Row<'_>) -> rusqlite::Result<DesktopGrant> {
    let scope: String = r.get(2)?;
    let scope = match scope.as_str() {
        "read" => DesktopScope::Read,
        "operate" => DesktopScope::Operate,
        "manage" => DesktopScope::Manage,
        _ => return Err(rusqlite::Error::InvalidQuery),
    };
    Ok(DesktopGrant {
        id: r.get(0)?,
        name: r.get(1)?,
        scope,
        created_at_ms: r.get(3)?,
        last_used_at_ms: r.get(4)?,
    })
}
