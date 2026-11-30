//! ADR 0008: the materialization state of each revision's declared remote
//! model source, per host.
//!
//! A revision whose `model.source` is `huggingface` or `http` is accepted with
//! its source `pending` on the host it resolved on. A host asked to
//! materialize it (`MaterializeSource`) reports `downloading` progress, then
//! `verified` or `failed` with a closed reason; the server records each
//! answer here. Until one host holds a verified copy the revision's
//! activation waits (`model_source_pending`), and its checkpoint digest is not
//! measured: there is nothing on disk to measure. A terminal failure (a hash
//! mismatch, a size over the host's limit, a policy refusal) refuses the
//! activation (`model_source_failed`) until a new revision is deployed.
//!
//! Deleting a deployment never deletes a materialized copy (SPEC §6.3). The
//! rows of a deleted deployment stop counting as references, which is what
//! lets `capyctl prune sources` reclaim the copy explicitly.

use crate::dispatch::{check_session, CoordinatorSession};
use crate::lifecycle::LifecycleError;
use capyctl_config::effective::EffectiveDeployment;
use capyctl_config::model_source::reason;
use rusqlite::{params, OptionalExtension, Transaction, TransactionBehavior};
use serde::Serialize;

#[derive(Debug, thiserror::Error)]
pub enum ModelSourceError {
    #[error("invalid model source input")]
    Invalid,
    #[error("stale coordinator session")]
    StaleSession,
    #[error("deployment revision not found")]
    NotFound,
    #[error("corrupt stored model source state")]
    CorruptStoredData,
    #[error(transparent)]
    Sql(#[from] rusqlite::Error),
}
type Result<T> = std::result::Result<T, ModelSourceError>;

/// Where one host's copy of a revision's source stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SourceState {
    Pending,
    Downloading,
    Verified,
    Failed,
}

impl SourceState {
    fn parse(value: &str) -> Result<Self> {
        Ok(match value {
            "pending" => Self::Pending,
            "downloading" => Self::Downloading,
            "verified" => Self::Verified,
            "failed" => Self::Failed,
            _ => return Err(ModelSourceError::CorruptStoredData),
        })
    }
    fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Downloading => "downloading",
            Self::Verified => "verified",
            Self::Failed => "failed",
        }
    }
}

/// One host's source record, as status reports it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ModelSourceRecord {
    pub host_id: String,
    /// The directory, relative to the host's model store.
    pub source_key: String,
    pub state: SourceState,
    pub bytes_done: u64,
    pub bytes_total: u64,
    /// `failed` only: a closed category (`hash_mismatch`, `too_large`, ...).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    pub detail: String,
    /// `failed` only: the same declaration will fail again; no retry.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub terminal: bool,
}

/// A host's answer to one MaterializeSource request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceReport {
    pub state: SourceState,
    pub bytes_done: u64,
    pub bytes_total: u64,
    pub reason: Option<String>,
    pub detail: String,
}

/// A current revision whose source a host must still materialize.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingSource {
    pub deployment_id: String,
    pub revision: i64,
    pub generation: i64,
    pub host_id: String,
    pub source_key: String,
    pub effective: EffectiveDeployment,
}

/// Record a newly accepted revision's remote sources (its weights and, ADR
/// 0008 amendment 2026-10-08, its drafter) as pending on the host it
/// resolved on, one row per source. A local source has no row.
///
/// A copy already verified on that host for a deployment that still exists is
/// the same bytes (the store key pins repository, commit and file patterns),
/// and `capyctl prune sources` never removes a copy an existing deployment
/// references, so the new revision starts `verified` with that copy's sizes.
/// Found live 2026-09-25: a second deployment of a downloaded model started
/// `pending`, and `deploy --activate` was refused `model_source_pending` while
/// the copy sat verified on the host.
pub(crate) fn insert_accepted(
    tx: &Transaction<'_>,
    deployment: &str,
    revision: i64,
    effective: &EffectiveDeployment,
    now_ms: i64,
) -> rusqlite::Result<()> {
    for (source, _) in effective.model.sources() {
        let Some(key) = source.store_key() else {
            continue;
        };
        let verified: Option<(i64, i64)> = tx
            .query_row(
                "SELECT s.bytes_done,s.bytes_total FROM model_sources s JOIN deployments d ON d.id=s.deployment_id WHERE s.host_id=?1 AND s.source_key=?2 AND s.state='verified' ORDER BY s.updated_at_ms DESC LIMIT 1",
                params![effective.host.name, key],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let (state, done, total) = match verified {
            Some((done, total)) => ("verified", done, total),
            None => ("pending", 0, 0),
        };
        tx.execute(
            "INSERT OR IGNORE INTO model_sources(deployment_id,revision,host_id,source_key,state,bytes_done,bytes_total,reason,terminal,updated_at_ms) VALUES(?1,?2,?3,?4,?5,?6,?7,NULL,0,?8)",
            params![deployment, revision, effective.host.name, key, state, done, total, now_ms],
        )?;
    }
    Ok(())
}

/// ADR 0008: activation waits until some host holds a verified copy of every
/// source the revision names, and is refused once every host's attempt
/// failed terminally (any one of its sources).
pub(crate) fn admit_start(
    tx: &Transaction<'_>,
    deployment: &str,
    revision: i64,
) -> std::result::Result<(), LifecycleError> {
    use std::collections::{BTreeMap, BTreeSet};
    let rows: Vec<(String, String, String, bool)> = tx
        .prepare("SELECT host_id,source_key,state,terminal FROM model_sources WHERE deployment_id=?1 AND revision=?2")?
        .query_map(params![deployment, revision], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
        })?
        .collect::<rusqlite::Result<_>>()?;
    // The revision's sources are the keys any host records (the host it
    // resolved on records them all at acceptance). Per host: the keys it
    // holds verified, and whether one of its sources failed terminally.
    let keys: BTreeSet<&str> = rows.iter().map(|(_, key, _, _)| key.as_str()).collect();
    let mut hosts: BTreeMap<&str, (BTreeSet<&str>, bool)> = BTreeMap::new();
    for (host, key, state, terminal) in &rows {
        let entry = hosts.entry(host.as_str()).or_default();
        if state == "verified" {
            entry.0.insert(key.as_str());
        }
        entry.1 |= state == "failed" && *terminal;
    }
    if hosts.is_empty() || hosts.values().any(|(verified, _)| *verified == keys) {
        return Ok(());
    }
    if hosts.values().all(|(_, failed)| *failed) {
        return Err(LifecycleError::ModelSourceFailed);
    }
    Err(LifecycleError::ModelSourcePending)
}

/// Whether the digest of this revision may be measured on `host`: a revision
/// with a remote source is measured only where its copy is verified.
pub(crate) const DIGEST_READY_CLAUSE: &str = "NOT EXISTS(SELECT 1 FROM model_sources s WHERE s.deployment_id=c.deployment_id AND s.revision=c.revision AND s.host_id=c.host_id AND s.state<>'verified')";

/// One stored row: host, key, state, done, total, reason, terminal, detail.
type StoredRow = (
    String,
    String,
    String,
    i64,
    i64,
    Option<String>,
    bool,
    String,
);

fn read_all(
    tx: &Transaction<'_>,
    deployment: &str,
    revision: i64,
) -> Result<Vec<ModelSourceRecord>> {
    let rows: Vec<StoredRow> = tx
        .prepare("SELECT host_id,source_key,state,bytes_done,bytes_total,reason,terminal,detail FROM model_sources WHERE deployment_id=?1 AND revision=?2 ORDER BY host_id,source_key")?
        .query_map(params![deployment, revision], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?))
        })?
        .collect::<rusqlite::Result<_>>()?;
    rows.into_iter()
        .map(
            |(host_id, source_key, state, done, total, reason, terminal, detail)| {
                Ok(ModelSourceRecord {
                    host_id,
                    source_key,
                    state: SourceState::parse(&state)?,
                    bytes_done: u64::try_from(done)
                        .map_err(|_| ModelSourceError::CorruptStoredData)?,
                    bytes_total: u64::try_from(total)
                        .map_err(|_| ModelSourceError::CorruptStoredData)?,
                    reason,
                    detail,
                    terminal,
                })
            },
        )
        .collect()
}

impl crate::Store {
    /// Every host's record of each of one revision's sources.
    pub fn model_sources(&self, deployment: &str, revision: i64) -> Result<Vec<ModelSourceRecord>> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Deferred)?;
        read_all(&tx, deployment, revision)
    }

    /// One host's record of one of a revision's sources.
    pub fn model_source(
        &self,
        deployment: &str,
        revision: i64,
        host_id: &str,
        source_key: &str,
    ) -> Result<Option<ModelSourceRecord>> {
        Ok(self
            .model_sources(deployment, revision)?
            .into_iter()
            .find(|record| record.host_id == host_id && record.source_key == source_key))
    }

    /// Current revisions whose source is still to be materialized on its host
    /// (pending, downloading, or failed with a retryable reason), oldest first.
    pub fn pending_model_sources(&self) -> Result<Vec<PendingSource>> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Deferred)?;
        let rows: Vec<(String, i64, i64, String, String)> = tx
            .prepare("SELECT s.deployment_id,s.revision,COALESCE((SELECT i.generation FROM deployment_instances i WHERE i.deployment_id=s.deployment_id AND i.host_id=s.host_id AND i.generation IS NOT NULL ORDER BY i.generation DESC LIMIT 1),d.current_generation),s.host_id,s.source_key FROM model_sources s JOIN deployments d ON d.id=s.deployment_id AND d.revision=s.revision WHERE s.state<>'verified' AND NOT (s.state='failed' AND s.terminal=1) ORDER BY s.updated_at_ms,s.deployment_id LIMIT 256")?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))?
            .collect::<rusqlite::Result<_>>()?;
        rows.into_iter()
            .map(|(deployment_id, revision, generation, host_id, source_key)| {
                let raw: String = tx
                    .query_row(
                        "SELECT effective_json FROM effective_revisions WHERE deployment_id=?1 AND revision=?2",
                        params![deployment_id, revision],
                        |r| r.get(0),
                    )
                    .optional()?
                    .ok_or(ModelSourceError::NotFound)?;
                let effective = capyctl_config::effective::decode_effective_snapshot(&raw)
                    .map_err(|_| ModelSourceError::CorruptStoredData)?;
                Ok(PendingSource {
                    deployment_id,
                    revision,
                    generation,
                    host_id,
                    source_key,
                    effective,
                })
            })
            .collect()
    }

    /// Record a host's answer about one of a revision's sources. A host with
    /// no row for it yet (a placement on another allowed host) gets one,
    /// provided the revision resolved there and names that source. A
    /// verified record is never downgraded by a later answer from the same
    /// host.
    #[allow(clippy::too_many_arguments)]
    pub fn record_model_source(
        &self,
        session: &CoordinatorSession,
        deployment: &str,
        revision: i64,
        host_id: &str,
        source_key: &str,
        report: &SourceReport,
        now_ms: i64,
    ) -> Result<()> {
        let valid_reason = match (report.state, report.reason.as_deref()) {
            (SourceState::Failed, Some(reason)) => reason::ALL.contains(&reason),
            (SourceState::Failed, None) => false,
            (_, None) => true,
            (_, Some(_)) => false,
        };
        if host_id.is_empty()
            || !source_key.starts_with("sources/")
            || now_ms < 0
            || !valid_reason
            || !capyctl_config::model_source::valid_failure_detail(&report.detail)
            || (report.state != SourceState::Failed && !report.detail.is_empty())
            || report.bytes_done > report.bytes_total && report.bytes_total > 0
        {
            return Err(ModelSourceError::Invalid);
        }
        let done = i64::try_from(report.bytes_done).map_err(|_| ModelSourceError::Invalid)?;
        let total = i64::try_from(report.bytes_total).map_err(|_| ModelSourceError::Invalid)?;
        let terminal = report.reason.as_deref().is_some_and(reason::terminal);
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        check_session(&tx, session).map_err(|_| ModelSourceError::StaleSession)?;
        let known: Option<String> = tx
            .query_row(
                "SELECT state FROM model_sources WHERE deployment_id=?1 AND revision=?2 AND host_id=?3 AND source_key=?4",
                params![deployment, revision, host_id, source_key],
                |r| r.get(0),
            )
            .optional()?;
        match known {
            Some(state) if state == "verified" => {
                tx.commit()?;
                return Ok(());
            }
            Some(_) => {}
            None => {
                // ADR 0013 §3: only a host this revision resolved on, and only
                // a source it names (ADR 0008 amendment 2026-10-08: its
                // weights' or its drafter's).
                let (_, effective) =
                    crate::checkpoint_digests::frozen_revision(&tx, deployment, revision)
                        .map_err(|_| ModelSourceError::NotFound)?;
                let named = effective
                    .model
                    .sources()
                    .any(|(source, _)| source.store_key().as_deref() == Some(source_key));
                if !named
                    || !crate::checkpoint_digests::is_resolved_host(
                        &tx, deployment, revision, &effective, host_id,
                    )
                    .map_err(|_| ModelSourceError::CorruptStoredData)?
                {
                    return Err(ModelSourceError::Invalid);
                }
            }
        }
        tx.execute(
            "INSERT INTO model_sources(deployment_id,revision,host_id,source_key,state,bytes_done,bytes_total,reason,terminal,updated_at_ms,detail) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11)
             ON CONFLICT(deployment_id,revision,host_id,source_key) DO UPDATE SET state=excluded.state,bytes_done=excluded.bytes_done,bytes_total=excluded.bytes_total,reason=excluded.reason,terminal=excluded.terminal,updated_at_ms=excluded.updated_at_ms,detail=excluded.detail",
            params![deployment, revision, host_id, source_key, report.state.as_str(), done, total, report.reason, terminal, now_ms, report.detail],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// SPEC §6.3, ADR 0008: every store key a deployment that still exists
    /// references (any of its revisions), for `capyctl prune sources`.
    pub fn referenced_model_sources(&self) -> Result<Vec<String>> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Deferred)?;
        let keys = tx
            .prepare("SELECT DISTINCT s.source_key FROM model_sources s JOIN deployments d ON d.id=s.deployment_id ORDER BY s.source_key")?
            .query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        Ok(keys)
    }
}

#[cfg(test)]
mod tests;
