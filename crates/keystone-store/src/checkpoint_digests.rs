//! ADR 0014 §7 (WE3): the recorded checkpoint digest of each deployment
//! revision.
//!
//! A deployment is accepted with its digest `pending` (R12
//! `checkpoint_digest_pending`); a host holding the checkpoint measures it and
//! the server records the digest here, with the weights bytes the manifest
//! supplies (ADR 0014 §5). A declared `model.content_fingerprint` in digest form
//! is the expectation the measurement must meet. Every later launch and wake
//! carries the recorded digest to its host, which refuses a checkpoint that
//! does not measure to it.
//!
//! A revision whose memory request is derived from the weights cannot be
//! resolved before the digest exists. It is frozen `provisional` (resolved with
//! zero weights, a bound nothing may reserve) and its activation waits; the
//! recorded weights then re-resolve it exactly and replace the frozen revision
//! before anything references it. Any other revision may activate while its
//! digest is pending: its first placement measures and records the digest
//! before the launch is sent.
//!
//! Owner decision 2026-09-22: state from before WE3 keeps working. A revision
//! accepted before v20 has no row; running launches of it are adopted
//! unchanged, and its next launch records the digest on first placement.

use crate::dispatch::{check_session, CoordinatorSession};
use crate::lifecycle::LifecycleError;
use keystone_config::effective::{
    declared_checkpoint_digest, is_checkpoint_digest, resolve_snapshot_with_checkpoint,
    CheckpointFacts, DigestProvenance, EffectiveDeployment,
};
use rusqlite::{params, OptionalExtension, Transaction, TransactionBehavior};
use serde::{Deserialize, Serialize};

/// v55 (ADR 0033 §7, amendment A12): add `model_type` to
/// `checkpoint_digests` and `checkpoint_sizes`, each unless a store rolled
/// back from v55 or later still has it.
pub(crate) fn migrate_v55(tx: &Transaction<'_>) -> rusqlite::Result<()> {
    for table in ["checkpoint_digests", "checkpoint_sizes"] {
        let present: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_info(?1) WHERE name='model_type')",
            [table],
            |r| r.get(0),
        )?;
        if !present {
            tx.execute_batch(&format!(
                "ALTER TABLE {table} ADD COLUMN model_type TEXT
                   CHECK(model_type IS NULL OR length(model_type) BETWEEN 1 AND 128);"
            ))?;
        }
    }
    Ok(())
}

/// ADR 0033 §7 (amendment A12): whether `model_type`, when named, is a
/// table key as the qualified parking table compares it.
fn valid_model_type(model_type: Option<&str>) -> bool {
    model_type.is_none_or(|model_type| {
        keystone_config::lmcache::table_key(model_type) == Some(model_type)
    })
}

/// ADR 0034 §4: B and C as the v61 columns hold them, both positive (a
/// basis naming zero, or beyond SQLite's integers, is refused as invalid);
/// `None` (an older host, or a shape the fit cannot read) writes NULL.
fn pool_basis_columns(
    basis: Option<keystone_config::lmcache::PoolBasis>,
) -> Option<(Option<i64>, Option<i64>)> {
    let Some(basis) = basis else {
        return Some((None, None));
    };
    let positive = |value: u64| i64::try_from(value).ok().filter(|value| *value > 0);
    Some((
        Some(positive(basis.bytes_per_token)?),
        Some(positive(basis.context_tokens)?),
    ))
}

/// ADR 0033 §7 (amendment A12): the checkpoint model type a host reported
/// for this revision: with its recorded digest, else with its sizing while
/// the digest is pending. `None` before either names one.
pub(crate) fn recorded_model_type(
    conn: &rusqlite::Connection,
    deployment: &str,
    revision: i64,
) -> rusqlite::Result<Option<String>> {
    conn.query_row(
        "SELECT COALESCE(
            (SELECT model_type FROM checkpoint_digests
              WHERE deployment_id=?1 AND revision=?2 AND state='recorded'),
            (SELECT model_type FROM checkpoint_sizes WHERE deployment_id=?1 AND revision=?2))",
        params![deployment, revision],
        |r| r.get(0),
    )
}

/// v61 (ADR 0034 §4): add `kv_bytes_per_token` and `pool_context_tokens`
/// to `checkpoint_digests` and `checkpoint_sizes`, each unless a store
/// rolled back from v61 or later still has it.
pub(crate) fn migrate_v61(tx: &Transaction<'_>) -> rusqlite::Result<()> {
    for table in ["checkpoint_digests", "checkpoint_sizes"] {
        for column in ["kv_bytes_per_token", "pool_context_tokens"] {
            let present: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM pragma_table_info(?1) WHERE name=?2)",
                params![table, column],
                |r| r.get(0),
            )?;
            if !present {
                tx.execute_batch(&format!(
                    "ALTER TABLE {table} ADD COLUMN {column} INTEGER
                       CHECK({column} IS NULL OR {column}>0);"
                ))?;
            }
        }
    }
    Ok(())
}

/// ADR 0034 §4: B and C for an enrolled host's launch of this revision, as
/// the host that read the checkpoint reported them: with its recorded
/// digest, else with its sizing while the digest is pending. `None` before
/// either names both (a host from before ADR 0034 never does), which sizes
/// the 4 GiB default.
pub(crate) fn recorded_pool_basis(
    conn: &rusqlite::Connection,
    deployment: &str,
    revision: i64,
) -> rusqlite::Result<Option<keystone_config::lmcache::PoolBasis>> {
    let read = |sql: &str| -> rusqlite::Result<Option<(i64, i64)>> {
        Ok(conn
            .query_row(sql, params![deployment, revision], |r| {
                Ok((r.get::<_, Option<i64>>(0)?, r.get::<_, Option<i64>>(1)?))
            })
            .optional()?
            .and_then(|(bytes, tokens)| bytes.zip(tokens)))
    };
    let found = match read(
        "SELECT kv_bytes_per_token,pool_context_tokens FROM checkpoint_digests
          WHERE deployment_id=?1 AND revision=?2 AND state='recorded'",
    )? {
        Some(found) => Some(found),
        None => read(
            "SELECT kv_bytes_per_token,pool_context_tokens FROM checkpoint_sizes
              WHERE deployment_id=?1 AND revision=?2",
        )?,
    };
    Ok(found.and_then(|(bytes, tokens)| {
        Some(keystone_config::lmcache::PoolBasis {
            bytes_per_token: u64::try_from(bytes).ok().filter(|b| *b > 0)?,
            context_tokens: u64::try_from(tokens).ok().filter(|t| *t > 0)?,
        })
    }))
}

/// The closed diagnostic categories a pending digest may carry.
const REASONS: &[&str] = &[
    "invalid_root",
    "unsafe_file",
    "too_large",
    "changed",
    "io_error",
    "unauthorized",
    "not_materializable",
    "host_unavailable",
];

#[derive(Debug, thiserror::Error)]
pub enum CheckpointDigestError {
    #[error("invalid checkpoint digest input")]
    Invalid,
    #[error("stale coordinator session")]
    StaleSession,
    #[error("deployment revision not found")]
    NotFound,
    #[error("corrupt stored checkpoint digest")]
    CorruptStoredData,
    /// ADR 0014 §7: the reporting host is not one the revision resolved on.
    #[error("the reporting host did not resolve this revision")]
    UnresolvedHost,
    #[error(transparent)]
    Sql(#[from] rusqlite::Error),
}
type Result<T> = std::result::Result<T, CheckpointDigestError>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DigestState {
    Pending,
    Recorded,
    Mismatch,
    Unusable,
}

impl DigestState {
    fn parse(value: &str) -> Result<Self> {
        Ok(match value {
            "pending" => Self::Pending,
            "recorded" => Self::Recorded,
            "mismatch" => Self::Mismatch,
            "unusable" => Self::Unusable,
            _ => return Err(CheckpointDigestError::CorruptStoredData),
        })
    }
}

/// #332: proven exact-copy safetensors files excluded from loader weight sizing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExcludedWeightFiles {
    pub file_count: u64,
    pub total_bytes: u64,
    pub files: Vec<ExcludedWeightFile>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExcludedWeightFile {
    pub path: String,
    pub bytes: u64,
}

pub(crate) fn parse_excluded_weight_files(json: &str) -> Option<ExcludedWeightFiles> {
    if json.len() > 4096 {
        return None;
    }
    let mut evidence: ExcludedWeightFiles = serde_json::from_str(json).ok()?;
    evidence
        .files
        .sort_unstable_by(|a, b| b.bytes.cmp(&a.bytes).then_with(|| a.path.cmp(&b.path)));
    let listed_bytes = evidence
        .files
        .iter()
        .try_fold(0u64, |sum, file| sum.checked_add(file.bytes))?;
    (evidence.files.len() <= 16
        && evidence.file_count >= evidence.files.len() as u64
        && evidence.total_bytes >= listed_bytes
        && (evidence.file_count > 0 || evidence.total_bytes == 0)
        && evidence.files.iter().all(|file| {
            !file.path.is_empty()
                && file.path.len() <= 256
                && file
                    .path
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"._-/+=@".contains(&byte))
                && file
                    .path
                    .split('/')
                    .all(|part| !part.is_empty() && part != "." && part != "..")
        }))
    .then_some(evidence)
}

/// Bounded transient evidence, never an input to checkpoint accounting.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct OtherWeightFiles {
    file_count: u64,
    total_bytes: u64,
    files: Vec<OtherWeightFile>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct OtherWeightFile {
    path: String,
    bytes: u64,
}

fn parse_other_weight_files(json: &str) -> Option<OtherWeightFiles> {
    if json.len() > 4096 {
        return None;
    }
    let mut evidence: OtherWeightFiles = serde_json::from_str(json).ok()?;
    evidence
        .files
        .sort_unstable_by(|a, b| b.bytes.cmp(&a.bytes).then_with(|| a.path.cmp(&b.path)));
    let listed_bytes = evidence
        .files
        .iter()
        .try_fold(0u64, |sum, file| sum.checked_add(file.bytes))?;
    (evidence.files.len() <= 3
        && evidence.file_count >= evidence.files.len() as u64
        && evidence.total_bytes >= listed_bytes
        && (evidence.file_count > 0 || evidence.total_bytes == 0)
        && evidence.files.iter().all(|file| {
            !file.path.is_empty()
                && file.path.len() <= 256
                && file
                    .path
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"._-/+=@".contains(&byte))
                && file
                    .path
                    .split('/')
                    .all(|part| !part.is_empty() && part != "." && part != "..")
        }))
    .then_some(evidence)
}

fn sizing_refusal_hint(
    mut reason: String,
    evidence: &OtherWeightFiles,
    source: &keystone_config::model_source::ModelSource,
) -> String {
    use std::fmt::Write;
    if evidence.file_count == 0
        || !reason.contains("derived KV cache")
        || !reason.contains("not positive")
    {
        return reason;
    }
    if let Some(start) = reason.find("; weight files outside root index") {
        reason.truncate(start);
    }
    // Leave room for the complete bounded file list and documentation reference.
    if reason.len() > 768 {
        let mut end = 768;
        while !reason.is_char_boundary(end) {
            end -= 1;
        }
        reason.truncate(end);
    }
    let _ = write!(
            reason,
            "; weight files outside root index across the whole source ({} files, {} bytes) may or may not be loaded",
            evidence.file_count, evidence.total_bytes,
        );
    if !evidence.files.is_empty() {
        reason.push_str("; largest:");
    }
    for (index, file) in evidence.files.iter().enumerate() {
        if index > 0 {
            reason.push(';');
        }
        let _ = write!(reason, " {} ({} bytes)", file.path, file.bytes);
    }
    reason.push_str(
            " See \"Selecting model source files\" in the configuration guide (docs/operations/configuration.md) for source-file selection.",
        );
    match source {
            keystone_config::model_source::ModelSource::HuggingFace { .. } => reason.push_str(
                " If the engine does not load them, name only the files it needs with model.source.huggingface.files, or adjust the memory limits.",
            ),
            _ => reason.push_str(
                " Remove the copies the engine does not load from the model directory, or adjust the memory limits.",
            ),
        }
    if reason.len() > 2048 {
        let mut end = 2048;
        while !reason.is_char_boundary(end) {
            end -= 1;
        }
        reason.truncate(end);
    }
    reason
}

/// One revision's checkpoint digest record, as status reports it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CheckpointDigest {
    pub state: DigestState,
    pub host_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expected: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub digest: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub weights_bytes: Option<i64>,
    /// ADR 0014 amendment A16: the hybrid state slot measured beside the
    /// weights, for a model that keeps one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state_slot_bytes: Option<i64>,
    /// The frozen revision waits for this digest before it may activate.
    pub provisional: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub diagnostic: Option<String>,
    /// ADR 0014 §7 (amendment of 2026-10-08): where the digest's file hashes
    /// came from (`measured`, `fetched` or `declared_trusted`), whenever a
    /// digest is stored. Status shows it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provenance: Option<DigestProvenance>,
    /// #332: non-indexed safetensors files proven to be exact copies of the
    /// indexed set and excluded from `weights_bytes`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub excluded_weight_files: Option<ExcludedWeightFiles>,
}

/// A current revision whose digest a host must still measure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingDigest {
    pub deployment_id: String,
    pub revision: i64,
    pub generation: i64,
    pub host_id: String,
    pub expected: Option<String>,
    pub effective: EffectiveDeployment,
    /// Owner decision 2026-09-23 (solo first start): the weights a sizing
    /// already recorded while the digest is pending, if any.
    pub weights_bytes: Option<i64>,
}

/// What recording a measured digest did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecordOutcome {
    /// The digest is (now, or already) the revision's recorded one.
    Recorded { digest: String, weights_bytes: i64 },
    /// The measured digest is not the declared expectation, or not the one
    /// already recorded; nothing on this checkpoint may launch.
    Mismatch,
    /// The measured weights do not resolve the revision's derived memory.
    Unusable,
}

/// Record a newly accepted revision's digest as pending. `provisional` marks a
/// revision frozen before the weights it derives its memory from were known.
pub(crate) fn insert_accepted(
    tx: &Transaction<'_>,
    deployment: &str,
    revision: i64,
    effective: &EffectiveDeployment,
    provisional: bool,
    now_ms: i64,
) -> rusqlite::Result<()> {
    tx.execute(
        "INSERT INTO checkpoint_digests(deployment_id,revision,state,host_id,expected,digest,weights_bytes,provisional,diagnostic,updated_at_ms) VALUES(?1,?2,'pending',?3,?4,NULL,NULL,?5,NULL,?6)",
        params![
            deployment,
            revision,
            effective.host.name,
            declared_checkpoint_digest(&effective.model.content_fingerprint),
            provisional,
            now_ms
        ],
    )?;
    Ok(())
}

/// v40 (ADR 0014 amendment A16): add `checkpoint_digests.state_slot_bytes`
/// unless a store rolled back from v40 or later still has it.
pub(crate) fn migrate_v40(tx: &Transaction<'_>) -> rusqlite::Result<()> {
    let present: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('checkpoint_digests') WHERE name='state_slot_bytes')",
        [],
        |r| r.get(0),
    )?;
    if !present {
        tx.execute_batch(
            "ALTER TABLE checkpoint_digests ADD COLUMN state_slot_bytes INTEGER
               CHECK(state_slot_bytes IS NULL OR state_slot_bytes>0);",
        )?;
    }
    Ok(())
}

/// v46 (ADR 0014 §7, amendment of 2026-10-08): add
/// `checkpoint_digests.provenance` unless a store rolled back from v46 or
/// later still has it. Every digest stored before v46 was measured in full.
pub(crate) fn migrate_v46(tx: &Transaction<'_>) -> rusqlite::Result<()> {
    let present: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('checkpoint_digests') WHERE name='provenance')",
        [],
        |r| r.get(0),
    )?;
    if !present {
        tx.execute_batch(
            "ALTER TABLE checkpoint_digests ADD COLUMN provenance TEXT
               CHECK(provenance IS NULL OR provenance IN ('measured','fetched','declared_trusted'));
             UPDATE checkpoint_digests SET provenance='measured' WHERE digest IS NOT NULL;",
        )?;
    }
    Ok(())
}

/// SPEC §6, ADR 0014 §7: activation of a revision waits while its frozen
/// resources depend on a digest still pending, is refused while its
/// checkpoint is known not to be the declared or recorded one, and is refused
/// with the stored reason while its memory does not resolve with the measured
/// weights.
pub(crate) fn admit_start(
    tx: &Transaction<'_>,
    deployment: &str,
    revision: i64,
) -> std::result::Result<(), LifecycleError> {
    let row: Option<(String, bool, Option<String>)> = tx
        .query_row(
            "SELECT state,provisional,diagnostic FROM checkpoint_digests WHERE deployment_id=?1 AND revision=?2",
            params![deployment, revision],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    match row {
        None => Ok(()),
        Some((state, provisional, diagnostic)) => match state.as_str() {
            "recorded" => Ok(()),
            "pending" if !provisional => Ok(()),
            "pending" => Err(LifecycleError::CheckpointDigestPending),
            // Discrete GPU design §11: a closed refusal the measured weights
            // met is the start's refusal (exit 4 for insufficient_device_memory).
            // ADR 0014 §7: any other reason is a configuration the measured
            // weights do not resolve; the digest matched, so never a mismatch.
            "unusable" => {
                let reason = diagnostic.unwrap_or_else(|| {
                    "the memory request does not resolve with the measured weights".to_owned()
                });
                Err(if closed_refusal(&reason) {
                    LifecycleError::CheckpointUnusable(reason)
                } else {
                    LifecycleError::CheckpointUnusableConfig(reason)
                })
            }
            "mismatch" => Err(LifecycleError::CheckpointMismatch),
            _ => Err(LifecycleError::CorruptStoredData),
        },
    }
}

/// Discrete GPU design §11: the resolution refusals a measured checkpoint can
/// meet that name their own closed code as a `<code>: ...` prefix.
const CLOSED_REFUSALS: &[&str] = &["insufficient_device_memory:", "host_backed_unavailable:"];

fn closed_refusal(text: &str) -> bool {
    CLOSED_REFUSALS.iter().any(|code| text.starts_with(code))
}

/// One stored row: state, host, expected, digest, weights, provisional,
/// diagnostic, state slot, provenance, excluded weight files JSON.
type StoredRow = (
    String,
    String,
    Option<String>,
    Option<String>,
    Option<i64>,
    bool,
    Option<String>,
    Option<i64>,
    Option<String>,
    Option<String>,
);

fn read(tx: &Transaction<'_>, deployment: &str, revision: i64) -> Result<Option<CheckpointDigest>> {
    let row: Option<StoredRow> = tx
        .query_row(
            "SELECT state,host_id,expected,digest,weights_bytes,provisional,diagnostic,state_slot_bytes,provenance,excluded_weight_files_json FROM checkpoint_digests WHERE deployment_id=?1 AND revision=?2",
            params![deployment, revision],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?, r.get(8)?, r.get(9)?)),
        )
        .optional()?;
    row.map(
        |(
            state,
            host_id,
            expected,
            digest,
            weights_bytes,
            provisional,
            diagnostic,
            state_slot_bytes,
            provenance,
            excluded_weight_files_json,
        )| {
            Ok(CheckpointDigest {
                state: DigestState::parse(&state)?,
                host_id,
                expected,
                digest,
                weights_bytes,
                state_slot_bytes,
                provisional,
                diagnostic,
                provenance: provenance
                    .map(|text| {
                        DigestProvenance::parse(&text)
                            .filter(|_| !text.is_empty())
                            .ok_or(CheckpointDigestError::CorruptStoredData)
                    })
                    .transpose()?,
                excluded_weight_files: excluded_weight_files_json
                    .as_deref()
                    .and_then(parse_excluded_weight_files)
                    .filter(|files| files.file_count > 0),
            })
        },
    )
    .transpose()
}

fn frozen(
    tx: &Transaction<'_>,
    deployment: &str,
    revision: i64,
) -> Result<(String, EffectiveDeployment)> {
    let raw: String = tx
        .query_row(
            "SELECT effective_json FROM effective_revisions WHERE deployment_id=?1 AND revision=?2",
            params![deployment, revision],
            |r| r.get(0),
        )
        .optional()?
        .ok_or(CheckpointDigestError::NotFound)?;
    let effective = keystone_config::effective::decode_effective_snapshot(&raw)
        .map_err(|_| CheckpointDigestError::CorruptStoredData)?;
    Ok((raw, effective))
}

/// Whether `host_id` is a host `revision` resolved on: the host its frozen
/// revision names, the host its digest was requested from, or an allowed host
/// the revision resolved on (ADR 0013 §3), by host id or enrolled host name.
fn resolved_host(
    tx: &Transaction<'_>,
    deployment: &str,
    revision: i64,
    effective: &EffectiveDeployment,
    host_id: &str,
) -> Result<bool> {
    if effective.host.name == host_id {
        return Ok(true);
    }
    Ok(tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM checkpoint_digests WHERE deployment_id=?1 AND revision=?2 AND host_id=?3)
             OR EXISTS(SELECT 1 FROM host_effective_revisions h WHERE h.deployment_id=?1 AND h.revision=?2
                          AND h.outcome='resolved'
                          AND (h.host_id=?3 OR EXISTS(SELECT 1 FROM enrolled_hosts e WHERE e.host_id=h.host_id AND e.host_name=?3)))",
        params![deployment, revision, host_id],
        |r| r.get(0),
    )?)
}

/// ADR 0008: the frozen revision, for the model-source records.
pub(crate) fn frozen_revision(
    tx: &Transaction<'_>,
    deployment: &str,
    revision: i64,
) -> Result<(String, EffectiveDeployment)> {
    frozen(tx, deployment, revision)
}

/// ADR 0008: whether `host_id` is a host `revision` resolved on.
pub(crate) fn is_resolved_host(
    tx: &Transaction<'_>,
    deployment: &str,
    revision: i64,
    effective: &EffectiveDeployment,
    host_id: &str,
) -> Result<bool> {
    resolved_host(tx, deployment, revision, effective, host_id)
}

/// ADR 0028 §6: one row per host and revision, holding that host's measurement.
fn upsert_host_digest(
    tx: &Transaction<'_>,
    deployment: &str,
    revision: i64,
    host_id: &str,
    digest: &str,
    now_ms: i64,
) -> rusqlite::Result<()> {
    tx.execute(
        "INSERT INTO checkpoint_host_digests(deployment_id,revision,host_id,digest,recorded_at_ms) VALUES(?1,?2,?3,?4,?5)
         ON CONFLICT(deployment_id,revision,host_id) DO UPDATE SET digest=excluded.digest,recorded_at_ms=excluded.recorded_at_ms",
        params![deployment, revision, host_id, digest, now_ms],
    )?;
    Ok(())
}

impl crate::Store {
    /// Add bounded transient evidence only to a nonpositive derived-KV
    /// refusal. Accepted measurements and frozen revisions remain immutable.
    #[allow(clippy::too_many_arguments)]
    pub fn note_checkpoint_other_weights(
        &self,
        session: &CoordinatorSession,
        deployment: &str,
        revision: i64,
        host_id: &str,
        digest: &str,
        other_weight_files_json: &str,
    ) -> Result<()> {
        if other_weight_files_json.is_empty() {
            return Ok(());
        }
        let Some(files) = parse_other_weight_files(other_weight_files_json) else {
            return Ok(());
        };
        if files.file_count == 0 {
            return Ok(());
        }
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        check_session(&tx, session).map_err(|_| CheckpointDigestError::StaleSession)?;
        let diagnostic: Option<String> = tx
            .query_row(
                "SELECT diagnostic FROM checkpoint_digests WHERE deployment_id=?1 AND revision=?2
             AND host_id=?3 AND digest=?4 AND state='unusable' AND diagnostic IS NOT NULL",
                params![deployment, revision, host_id, digest],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(reason) = diagnostic {
            let (_, effective) = frozen(&tx, deployment, revision)?;
            let diagnostic = sizing_refusal_hint(reason, &files, &effective.model.source);
            tx.execute(
                "UPDATE checkpoint_digests SET diagnostic=?5
                 WHERE deployment_id=?1 AND revision=?2 AND host_id=?3 AND digest=?4",
                params![deployment, revision, host_id, digest, diagnostic],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// #332: record proven exact-copy safetensors files excluded from loader
    /// weight sizing so status surfaces can show them. Only the record that
    /// holds the measured `digest` is updated: a measurement that does not
    /// match the recorded checkpoint must not attach its file names to it.
    #[allow(clippy::too_many_arguments)]
    pub fn note_checkpoint_excluded_weights(
        &self,
        session: &CoordinatorSession,
        deployment: &str,
        revision: i64,
        host_id: &str,
        digest: &str,
        excluded_weight_files_json: &str,
    ) -> Result<()> {
        if excluded_weight_files_json.is_empty() {
            return Ok(());
        }
        let Some(files) = parse_excluded_weight_files(excluded_weight_files_json) else {
            return Ok(());
        };
        if files.file_count == 0 {
            return Ok(());
        }
        let normalized =
            serde_json::to_string(&files).map_err(|_| CheckpointDigestError::Invalid)?;
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        check_session(&tx, session).map_err(|_| CheckpointDigestError::StaleSession)?;
        tx.execute(
            "UPDATE checkpoint_digests SET excluded_weight_files_json=?5
             WHERE deployment_id=?1 AND revision=?2 AND host_id=?3 AND digest=?4",
            params![deployment, revision, host_id, digest, normalized],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// ADR 0028 §6: record the digest `host_id` measured for its copy of one
    /// revision's checkpoint. A later measurement by the same host replaces
    /// it. Agreement across hosts is the caller's check over
    /// [`Self::digests_for`]; the revision's own record is unchanged.
    pub fn record_digest(
        &self,
        deployment: &str,
        revision: i64,
        host_id: &str,
        digest: &str,
    ) -> Result<()> {
        if !is_checkpoint_digest(digest) || revision < 1 || host_id.trim().is_empty() {
            return Err(CheckpointDigestError::Invalid);
        }
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let known: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM deployments WHERE id=?1)",
            [deployment],
            |r| r.get(0),
        )?;
        if !known {
            return Err(CheckpointDigestError::NotFound);
        }
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis()
            .min(i64::MAX as u128) as i64;
        upsert_host_digest(&tx, deployment, revision, host_id, digest, now)?;
        tx.commit()?;
        Ok(())
    }

    /// ADR 0028 §6: every host's recorded digest of one revision, by host id.
    /// A single-host deployment has one entry, its host's.
    pub fn digests_for(
        &self,
        deployment: &str,
        revision: i64,
    ) -> Result<std::collections::BTreeMap<String, String>> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Deferred)?;
        let rows = tx
            .prepare(
                "SELECT host_id,digest FROM checkpoint_host_digests WHERE deployment_id=?1 AND revision=?2",
            )?
            .query_map(params![deployment, revision], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        tx.commit()?;
        Ok(rows)
    }

    /// The digest record of one revision, if it has one.
    pub fn checkpoint_digest(
        &self,
        deployment: &str,
        revision: i64,
    ) -> Result<Option<CheckpointDigest>> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Deferred)?;
        read(&tx, deployment, revision)
    }

    /// Current revisions whose digest is still pending, oldest first.
    pub fn pending_checkpoint_digests(&self) -> Result<Vec<PendingDigest>> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Deferred)?;
        // Fence a measurement by the instance on the measuring host, or the
        // deployment counter if none is placed. Only verified sources can be
        // measured. Exclude retired revisions before they can fill the batch.
        let mut statement = tx.prepare(&format!(
            "SELECT c.deployment_id,c.revision,COALESCE((SELECT i.generation FROM deployment_instances i
                 WHERE i.deployment_id=c.deployment_id AND i.host_id=c.host_id AND i.generation IS NOT NULL
                 ORDER BY i.generation DESC LIMIT 1),d.current_generation),c.host_id,c.expected,
                 COALESCE(c.weights_bytes,(SELECT z.weights_bytes FROM checkpoint_sizes z
                 WHERE z.deployment_id=c.deployment_id AND z.revision=c.revision)),e.effective_json
             FROM checkpoint_digests c JOIN deployments d ON d.id=c.deployment_id AND d.revision=c.revision
             JOIN effective_revisions e ON e.deployment_id=d.id AND e.revision=d.revision
             WHERE c.state='pending' AND {}
               AND CASE WHEN json_valid(e.effective_json) THEN json_extract(e.effective_json,'$.profile.engine') END IS NOT ?1
             ORDER BY c.updated_at_ms,c.deployment_id LIMIT 256",
            crate::model_sources::DIGEST_READY_CLAUSE
        ))?;
        let rows =
            statement.query_and_then([keystone_config::registration::RETIRED_ENGINE], |r| {
                Ok(PendingDigest {
                    deployment_id: r.get(0)?,
                    revision: r.get(1)?,
                    generation: r.get(2)?,
                    host_id: r.get(3)?,
                    expected: r.get(4)?,
                    weights_bytes: r.get(5)?,
                    effective: keystone_config::effective::decode_effective_snapshot(
                        &r.get::<_, String>(6)?,
                    )
                    .map_err(|_| CheckpointDigestError::CorruptStoredData)?,
                })
            })?;
        rows.collect()
    }

    /// The digest a launch of this revision must carry: the recorded digest
    /// and the weights bytes the frozen revision was resolved with (ADR 0014
    /// §5: both sides resolve with the same facts). `None` while not recorded.
    pub fn recorded_checkpoint(&self, deployment: &str, revision: i64) -> Result<Option<String>> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Deferred)?;
        Ok(read(&tx, deployment, revision)?
            .filter(|record| record.state == DigestState::Recorded)
            .and_then(|record| record.digest))
    }

    /// Note why a pending digest could not be measured yet. Only a closed
    /// category is kept; the digest stays pending.
    pub fn note_checkpoint_digest_refusal(
        &self,
        session: &CoordinatorSession,
        deployment: &str,
        revision: i64,
        reason: &str,
        now_ms: i64,
    ) -> Result<()> {
        if !REASONS.contains(&reason) || now_ms < 0 {
            return Err(CheckpointDigestError::Invalid);
        }
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        check_session(&tx, session).map_err(|_| CheckpointDigestError::StaleSession)?;
        tx.execute(
            "UPDATE checkpoint_digests SET diagnostic=?3,updated_at_ms=?4 WHERE deployment_id=?1 AND revision=?2 AND state='pending'",
            params![deployment, revision, reason, now_ms],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Owner decision 2026-09-23 (solo first start): record the weights a host
    /// sized (a stat walk, no hash) for a revision whose digest is pending, so
    /// a first start's startup estimate uses them before the digest exists,
    /// and (ADR 0033 §7, amendment A12) the checkpoint's model type the host
    /// read, which a remote launch's LMCache plan compares before the digest
    /// exists, and (ADR 0034 §4) the KV bytes per token and the context the
    /// host computed, which an automatic pool is sized from. The digest stays
    /// pending; its own measurement later records the weights it hashed.
    /// Returns whether anything was recorded (only a pending revision with no
    /// weights yet takes them).
    #[allow(clippy::too_many_arguments)]
    pub fn record_checkpoint_weights(
        &self,
        session: &CoordinatorSession,
        deployment: &str,
        revision: i64,
        host_id: &str,
        weights_bytes: i64,
        model_type: Option<&str>,
        pool_basis: Option<keystone_config::lmcache::PoolBasis>,
        now_ms: i64,
    ) -> Result<bool> {
        let Some((bytes_per_token, context_tokens)) = pool_basis_columns(pool_basis) else {
            return Err(CheckpointDigestError::Invalid);
        };
        if weights_bytes < 0 || now_ms < 0 || host_id.is_empty() || !valid_model_type(model_type) {
            return Err(CheckpointDigestError::Invalid);
        }
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        check_session(&tx, session).map_err(|_| CheckpointDigestError::StaleSession)?;
        let changed = tx.execute(
            "INSERT OR IGNORE INTO checkpoint_sizes(deployment_id,revision,host_id,weights_bytes,sized_at_ms,model_type,kv_bytes_per_token,pool_context_tokens)
             SELECT ?1,?2,?4,?3,?5,?6,?7,?8 WHERE EXISTS(SELECT 1 FROM checkpoint_digests
               WHERE deployment_id=?1 AND revision=?2 AND host_id=?4 AND state='pending')",
            params![deployment, revision, weights_bytes, host_id, now_ms, model_type, bytes_per_token, context_tokens],
        )?;
        tx.commit()?;
        Ok(changed == 1)
    }

    /// ADR 0014 §7: record the digest a host measured for one revision.
    ///
    /// The first measurement becomes the recorded digest unless it differs
    /// from a declared expectation. Once recorded, a different measurement is
    /// a mismatch for the host that made it and changes nothing recorded. A
    /// provisional revision is re-resolved with the measured weights and its
    /// frozen revision (and acceptance receipt) replaced; nothing can reference
    /// it yet because its activation waited for this.
    #[allow(clippy::too_many_arguments)]
    pub fn record_checkpoint_digest(
        &self,
        session: &CoordinatorSession,
        deployment: &str,
        revision: i64,
        host_id: &str,
        digest: &str,
        weights_bytes: i64,
        now_ms: i64,
    ) -> Result<RecordOutcome> {
        self.record_checkpoint_measurement(
            session,
            deployment,
            revision,
            host_id,
            digest,
            weights_bytes,
            None,
            None,
            DigestProvenance::Measured,
            None,
            None,
            None,
            None,
            now_ms,
        )
    }

    /// [`Self::record_checkpoint_digest`] with the hybrid state slot the host
    /// measured beside the weights (ADR 0014 amendment A16) and the
    /// checkpoint's layout (ADR 0028 §5, amendment of 2026-10-07), which a
    /// provisional revision is re-resolved with too: a group member's share
    /// of the weights is taken with the layout, and with the checkpoint's
    /// tables (ADR 0014 amendment A20), which an engine that keeps them on
    /// disk is sized without, and with a llama.cpp launch's GGUF facts (ADR
    /// 0029 §9), which its request is derived from. Once recorded, a
    /// measurement naming another state slot is a mismatch, as for the
    /// weights; one naming none (an older host) is not. `provenance` is where
    /// the host's file hashes came from (ADR 0014 §7, amendment of
    /// 2026-10-08), kept with the digest it records. A host can only trust a
    /// declaration the revision makes, so `declared_trusted` for any other
    /// digest is refused as invalid and records nothing. `model_type` is the
    /// checkpoint's `config.json` `model_type` the host read (ADR 0033 §7,
    /// amendment A12), kept with the recorded digest for a remote launch's
    /// LMCache plan, and `pool_basis` the KV bytes per token and context the
    /// host computed (ADR 0034 §4), kept with it for an automatic pool; a
    /// digest recorded without them takes them from the same measurement
    /// later, as for the model type.
    #[allow(clippy::too_many_arguments)]
    pub fn record_checkpoint_measurement(
        &self,
        session: &CoordinatorSession,
        deployment: &str,
        revision: i64,
        host_id: &str,
        digest: &str,
        weights_bytes: i64,
        state_slot_bytes: Option<i64>,
        layout: Option<keystone_domain::member_weights::CheckpointLayout>,
        provenance: DigestProvenance,
        tables: Option<keystone_domain::disk_tables::CheckpointTables>,
        gguf: Option<keystone_domain::gguf::GgufFacts>,
        model_type: Option<&str>,
        pool_basis: Option<keystone_config::lmcache::PoolBasis>,
        now_ms: i64,
    ) -> Result<RecordOutcome> {
        self.record_checkpoint_measurement_with_excluded(
            session,
            deployment,
            revision,
            host_id,
            digest,
            weights_bytes,
            0,
            state_slot_bytes,
            layout,
            provenance,
            tables,
            gguf,
            model_type,
            pool_basis,
            now_ms,
        )
    }

    /// [`Self::record_checkpoint_measurement`] with the verified byte count of
    /// proven alternative-format copies excluded by weight narrowing (#332).
    /// When re-measuring a revision already recorded before narrowing existed,
    /// its stored weight count matches `weights_bytes + excluded_weight_bytes`
    /// even if the optional file-list diagnostic was omitted for exceeding
    /// 4096 bytes.
    #[allow(clippy::too_many_arguments)]
    pub fn record_checkpoint_measurement_with_excluded(
        &self,
        session: &CoordinatorSession,
        deployment: &str,
        revision: i64,
        host_id: &str,
        digest: &str,
        weights_bytes: i64,
        excluded_weight_bytes: u64,
        state_slot_bytes: Option<i64>,
        layout: Option<keystone_domain::member_weights::CheckpointLayout>,
        provenance: DigestProvenance,
        tables: Option<keystone_domain::disk_tables::CheckpointTables>,
        gguf: Option<keystone_domain::gguf::GgufFacts>,
        model_type: Option<&str>,
        pool_basis: Option<keystone_config::lmcache::PoolBasis>,
        now_ms: i64,
    ) -> Result<RecordOutcome> {
        let Some((bytes_per_token, context_tokens)) = pool_basis_columns(pool_basis) else {
            return Err(CheckpointDigestError::Invalid);
        };
        let Some(before_narrowing) = i64::try_from(excluded_weight_bytes)
            .ok()
            .and_then(|excluded| weights_bytes.checked_add(excluded))
        else {
            return Err(CheckpointDigestError::Invalid);
        };
        if !is_checkpoint_digest(digest)
            || weights_bytes < 0
            || state_slot_bytes.is_some_and(|bytes| bytes <= 0)
            || layout.is_some_and(|layout| !layout.is_valid())
            || tables.is_some_and(|tables| !tables.is_valid() || tables.bytes > weights_bytes)
            || gguf.is_some_and(|gguf| !gguf.is_valid())
            || !valid_model_type(model_type)
            || now_ms < 0
            || host_id.is_empty()
        {
            return Err(CheckpointDigestError::Invalid);
        }
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        check_session(&tx, session).map_err(|_| CheckpointDigestError::StaleSession)?;
        let (raw, effective) = frozen(&tx, deployment, revision)?;
        // ADR 0014 §7, SPEC §8: a digest is a measurement by a host this
        // revision resolved on; a report from any other host records nothing.
        if !resolved_host(&tx, deployment, revision, &effective, host_id)? {
            return Err(CheckpointDigestError::UnresolvedHost);
        }
        // ADR 0028 §6: the store keeps each host's own measurement as well.
        upsert_host_digest(&tx, deployment, revision, host_id, digest, now_ms)?;
        let existing = match read(&tx, deployment, revision)? {
            Some(record) => record,
            None => {
                // Accepted before v20: record on first placement.
                insert_accepted(&tx, deployment, revision, &effective, false, now_ms)?;
                read(&tx, deployment, revision)?.ok_or(CheckpointDigestError::CorruptStoredData)?
            }
        };
        if provenance == DigestProvenance::DeclaredTrusted
            && existing.expected.as_deref() != Some(digest)
        {
            return Err(CheckpointDigestError::Invalid);
        }
        match existing.state {
            DigestState::Recorded => {
                // #332: a revision recorded before proven copies were excluded
                // holds the un-narrowed weight count (weights_bytes +
                // excluded_weight_bytes). Accept that legacy count and return
                // the stored count it was sized with.
                let weights_match = existing.weights_bytes == Some(weights_bytes)
                    || (excluded_weight_bytes > 0
                        && existing.weights_bytes == Some(before_narrowing));
                let same = existing.digest.as_deref() == Some(digest)
                    && weights_match
                    && (existing.state_slot_bytes.is_none()
                        || state_slot_bytes.is_none()
                        || existing.state_slot_bytes == state_slot_bytes);
                // ADR 0033 §7 (amendment A12): a digest recorded before its
                // host reported model types (or before v55) takes the one
                // the same measurement names.
                if same && model_type.is_some() {
                    tx.execute(
                        "UPDATE checkpoint_digests SET model_type=?3 WHERE deployment_id=?1 AND revision=?2 AND model_type IS NULL",
                        params![deployment, revision, model_type],
                    )?;
                }
                // ADR 0034 §4: likewise B and C, both at once.
                if same && pool_basis.is_some() {
                    tx.execute(
                        "UPDATE checkpoint_digests SET kv_bytes_per_token=?3,pool_context_tokens=?4 WHERE deployment_id=?1 AND revision=?2 AND (kv_bytes_per_token IS NULL OR pool_context_tokens IS NULL)",
                        params![deployment, revision, bytes_per_token, context_tokens],
                    )?;
                }
                tx.commit()?;
                return Ok(if same {
                    RecordOutcome::Recorded {
                        digest: digest.into(),
                        weights_bytes: existing.weights_bytes.unwrap_or(weights_bytes),
                    }
                } else {
                    RecordOutcome::Mismatch
                });
            }
            DigestState::Mismatch => {
                tx.commit()?;
                return Ok(RecordOutcome::Mismatch);
            }
            DigestState::Unusable => {
                tx.commit()?;
                return Ok(RecordOutcome::Unusable);
            }
            DigestState::Pending => {}
        }
        if existing
            .expected
            .as_deref()
            .is_some_and(|expected| expected != digest)
        {
            tx.execute(
                "UPDATE checkpoint_digests SET state='mismatch',digest=?3,weights_bytes=?4,host_id=?5,diagnostic=NULL,updated_at_ms=?6,state_slot_bytes=?7,provenance=?8 WHERE deployment_id=?1 AND revision=?2",
                params![deployment, revision, digest, weights_bytes, host_id, now_ms, state_slot_bytes, provenance.code()],
            )?;
            tx.commit()?;
            return Ok(RecordOutcome::Mismatch);
        }
        if existing.provisional {
            let referenced: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM runtime_bindings WHERE deployment_id=?1 AND revision=?2) OR EXISTS(SELECT 1 FROM lifecycle_runs WHERE deployment_id=?1 AND revision=?2)",
                params![deployment, revision],
                |r| r.get(0),
            )?;
            if referenced {
                return Err(CheckpointDigestError::CorruptStoredData);
            }
            let facts = CheckpointFacts {
                weights_bytes: Some(weights_bytes),
                state_slot_bytes,
                layout,
                disk_tables: tables,
                gguf,
                // T42 / ADR 0029 §9: classify the existing bound's failure on
                // first measurement without changing stored revision rules.
                provisional_measurement: true,
                ..Default::default()
            };
            // Final review I7 (design §7): each GPU of a multi-GPU host is
            // re-resolved on its own, and one the measured weights no longer
            // fit is dropped as a placement option for this revision, never
            // the whole record. A host whose GPUs all drop, or whose own row
            // no longer resolves, is refused for the revision with a
            // diagnostic, whether or not another host resolves; the revision
            // is unusable only when no host resolves.
            let devices: Vec<(String, String, String, String)> = tx
                .prepare("SELECT host_id,device,effective_json,source_json FROM host_device_effective_revisions WHERE deployment_id=?1 AND revision=?2 ORDER BY host_id,device")?
                .query_map(params![deployment, revision], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
                })?
                .collect::<rusqlite::Result<_>>()?;
            let mut on_devices: std::collections::BTreeMap<
                String,
                Vec<(EffectiveDeployment, String)>,
            > = Default::default();
            let mut multi_gpu = std::collections::BTreeSet::new();
            // Written once it is known whether the revision resolves anywhere.
            type DeviceWrite = (String, String, Option<(String, String)>);
            let mut device_writes: Vec<DeviceWrite> = Vec::new();
            type HostWrite = (String, Option<(String, String, Option<String>)>);
            let mut host_writes: Vec<HostWrite> = Vec::new();
            for (host, device, frozen_json, source_json) in devices {
                multi_gpu.insert(host.clone());
                match resolve_snapshot_with_checkpoint(&frozen_json, facts) {
                    Ok(mut on_device) => {
                        on_device.routes.sort();
                        let device_json = serde_json::to_string(&on_device)
                            .map_err(|_| CheckpointDigestError::CorruptStoredData)?;
                        device_writes.push((
                            host.clone(),
                            device,
                            Some((device_json, on_device.recipe_fingerprint.clone())),
                        ));
                        on_devices
                            .entry(host)
                            .or_default()
                            .push((on_device, source_json));
                    }
                    Err(_) => device_writes.push((host, device, None)),
                }
            }
            // ADR 0013 §3: every host the revision resolved on was frozen with
            // the same placeholder; each is re-resolved with the same
            // measured facts. A multi-GPU host's own row is its first GPU
            // that still resolves. ADR 0035 §1a: a `topology: auto` host's
            // own row is re-resolved from itself, so its candidate table is
            // sized from the measured weights; each set of each size beside
            // it is re-resolved above, and one they no longer fit is dropped.
            let hosts: Vec<(String, String)> = tx
                .prepare("SELECT host_id,effective_json FROM host_effective_revisions WHERE deployment_id=?1 AND revision=?2 AND outcome='resolved' ORDER BY host_id")?
                .query_map(params![deployment, revision], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<rusqlite::Result<_>>()?;
            let any_hosts = !hosts.is_empty();
            let mut canonical: Option<EffectiveDeployment> = None;
            for (host, frozen_json) in hosts {
                let auto = serde_json::from_str::<serde_json::Value>(&frozen_json)
                    .is_ok_and(|frozen| frozen["topology"]["auto"].is_object());
                let resolved = if multi_gpu.contains(&host) && !auto {
                    on_devices
                        .get(&host)
                        .and_then(|resolved| resolved.first())
                        .map(|(on_device, source)| (on_device.clone(), Some(source.clone())))
                } else {
                    resolve_snapshot_with_checkpoint(&frozen_json, facts)
                        .ok()
                        .map(|mut on_host| {
                            on_host.routes.sort();
                            (on_host, None)
                        })
                };
                match resolved {
                    Some((on_host, source)) => {
                        let host_json = serde_json::to_string(&on_host)
                            .map_err(|_| CheckpointDigestError::CorruptStoredData)?;
                        host_writes.push((
                            host,
                            Some((host_json, on_host.recipe_fingerprint.clone(), source)),
                        ));
                        canonical.get_or_insert(on_host);
                    }
                    None => host_writes.push((host, None)),
                }
            }
            let canonical = match canonical {
                Some(resolved) => Ok(resolved),
                // A revision frozen before per-host rows existed.
                None if !any_hosts => {
                    resolve_snapshot_with_checkpoint(&raw, facts).map(|mut resolved| {
                        resolved.routes.sort();
                        resolved
                    })
                }
                None => resolve_snapshot_with_checkpoint(&raw, facts).and_then(|_| {
                    Err(keystone_config::ConfigError::new(
                        keystone_config::ConfigErrorCode::UnsupportedCombination,
                        "engine_config.memory.request",
                        "insufficient_device_memory: the measured weights fit none of the \
                         allowed hosts' GPUs",
                    ))
                }),
            };
            // Each host and GPU row is written in this transaction either way:
            // re-resolved where the weights resolve, refused where they do not.
            // Nothing is reserved yet, so nothing is released.
            for (host, device, write) in &device_writes {
                match write {
                    Some((json, fingerprint)) => tx.execute(
                        "UPDATE host_device_effective_revisions SET effective_json=?5,fingerprint=?6 WHERE deployment_id=?1 AND revision=?2 AND host_id=?3 AND device=?4",
                        params![deployment, revision, host, device, json, fingerprint],
                    )?,
                    None => tx.execute(
                        "DELETE FROM host_device_effective_revisions WHERE deployment_id=?1 AND revision=?2 AND host_id=?3 AND device=?4",
                        params![deployment, revision, host, device],
                    )?,
                };
            }
            for (host, write) in &host_writes {
                match write {
                    Some((json, fingerprint, source)) => tx.execute(
                        "UPDATE host_effective_revisions SET effective_json=?4,fingerprint=?5,source_json=COALESCE(?6,source_json) WHERE deployment_id=?1 AND revision=?2 AND host_id=?3",
                        params![deployment, revision, host, json, fingerprint, source],
                    )?,
                    None => tx.execute(
                        "DELETE FROM host_device_effective_revisions WHERE deployment_id=?1 AND revision=?2 AND host_id=?3",
                        params![deployment, revision, host],
                    )? + tx.execute(
                        "UPDATE host_effective_revisions SET outcome='refused',effective_json=NULL,fingerprint=NULL,diagnostic='does_not_resolve' WHERE deployment_id=?1 AND revision=?2 AND host_id=?3",
                        params![deployment, revision, host],
                    )?,
                };
            }
            match canonical {
                Ok(resolved) => {
                    let json = serde_json::to_string(&resolved)
                        .map_err(|_| CheckpointDigestError::CorruptStoredData)?;
                    tx.execute(
                        "UPDATE effective_revisions SET effective_json=?3,fingerprint=?4 WHERE deployment_id=?1 AND revision=?2",
                        params![deployment, revision, json, resolved.recipe_fingerprint],
                    )?;
                    crate::managed_configuration::reseal_migrated_receipt(
                        &tx, deployment, revision, &json, None, None,
                    )
                    .map_err(|_| CheckpointDigestError::CorruptStoredData)?;
                }
                Err(error) => {
                    // Discrete GPU design §11: a closed refusal keeps its code
                    // and numbers so a start is refused with it. ADR 0014 §7:
                    // any other reason is kept as the resolution's own text
                    // (its code, field and detail) so the operator learns why.
                    let reason = if closed_refusal(&error.detail) {
                        error.detail.clone()
                    } else {
                        error.to_string()
                    };
                    // ADR 0035 §§1, 13: a refusal for device memory names
                    // what would fit after its own reason (the per-GPU charge
                    // and the cards that would hold it), so the bound keeps
                    // the whole hint.
                    let diagnostic = keystone_domain::diagnostics::bound_chars(&reason, 1024);
                    tx.execute(
                        "UPDATE checkpoint_digests SET state='unusable',digest=?3,host_id=?4,diagnostic=?6,updated_at_ms=?5,provenance=?7 WHERE deployment_id=?1 AND revision=?2",
                        params![deployment, revision, digest, host_id, now_ms, diagnostic, provenance.code()],
                    )?;
                    tx.commit()?;
                    return Ok(RecordOutcome::Unusable);
                }
            }
        }
        tx.execute(
            "UPDATE checkpoint_digests SET state='recorded',digest=?3,weights_bytes=?4,host_id=?5,provisional=0,diagnostic=NULL,updated_at_ms=?6,state_slot_bytes=?7,provenance=?8,model_type=?9,kv_bytes_per_token=?10,pool_context_tokens=?11 WHERE deployment_id=?1 AND revision=?2",
            params![deployment, revision, digest, weights_bytes, host_id, now_ms, state_slot_bytes, provenance.code(), model_type, bytes_per_token, context_tokens],
        )?;
        tx.commit()?;
        Ok(RecordOutcome::Recorded {
            digest: digest.into(),
            weights_bytes,
        })
    }
}

#[cfg(test)]
mod tests;
