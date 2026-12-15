//! ADR 0053 §§5–7: durable video generation jobs, quota-bounded artifact
//! reservations, and completion callback delivery state.

use rusqlite::{params, OptionalExtension, Transaction, TransactionBehavior};
use serde::{Deserialize, Serialize};

use crate::{Store, StoreError};

/// ADR 0053 §§5–7: migration v72 durable table for asynchronous video jobs.
pub const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS video_jobs (
    id TEXT PRIMARY KEY NOT NULL,
    deployment_id TEXT NOT NULL,
    model TEXT NOT NULL,
    owner_key_id TEXT,
    status TEXT NOT NULL CHECK (status IN (
        'queued', 'in_progress', 'cancelling', 'completed', 'failed', 'cancelled', 'expired'
    )),
    progress INTEGER CHECK (progress IS NULL OR (progress >= 0 AND progress <= 100)),
    instance_generation INTEGER,
    lease_id TEXT,
    engine_job_id TEXT,
    error_code TEXT,
    error_message TEXT,
    reserved_artifact_bytes INTEGER NOT NULL DEFAULT 0 CHECK (reserved_artifact_bytes >= 0),
    artifact_path TEXT,
    artifact_bytes INTEGER,
    artifact_sha256 TEXT,
    artifact_content_type TEXT,
    callback_url TEXT,
    callback_status TEXT CHECK (callback_status IS NULL OR callback_status IN (
        'pending', 'delivered', 'failed'
    )),
    callback_attempts INTEGER NOT NULL DEFAULT 0 CHECK (callback_attempts >= 0),
    callback_last_status_code INTEGER,
    created_at_ms INTEGER NOT NULL,
    updated_at_ms INTEGER NOT NULL,
    completed_at_ms INTEGER,
    expires_at_ms INTEGER
);
CREATE INDEX IF NOT EXISTS video_jobs_status_idx ON video_jobs(status);
CREATE INDEX IF NOT EXISTS video_jobs_deployment_idx ON video_jobs(deployment_id, status);
CREATE INDEX IF NOT EXISTS video_jobs_expires_idx ON video_jobs(expires_at_ms) WHERE status = 'completed';
"#;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VideoJobStatus {
    Queued,
    InProgress,
    Cancelling,
    Completed,
    Failed,
    Cancelled,
    Expired,
}

impl VideoJobStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::InProgress => "in_progress",
            Self::Cancelling => "cancelling",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
            Self::Expired => "expired",
        }
    }

    pub fn parse(s: &str) -> Result<Self, StoreError> {
        match s {
            "queued" => Ok(Self::Queued),
            "in_progress" => Ok(Self::InProgress),
            "cancelling" => Ok(Self::Cancelling),
            "completed" => Ok(Self::Completed),
            "failed" => Ok(Self::Failed),
            "cancelled" => Ok(Self::Cancelled),
            "expired" => Ok(Self::Expired),
            _ => Err(StoreError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("invalid video_jobs.status `{s}`"),
            ))),
        }
    }

    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Completed | Self::Failed | Self::Cancelled | Self::Expired
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CallbackStatus {
    Pending,
    Delivered,
    Failed,
}

impl CallbackStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Delivered => "delivered",
            Self::Failed => "failed",
        }
    }

    pub fn parse(s: &str) -> Result<Self, StoreError> {
        match s {
            "pending" => Ok(Self::Pending),
            "delivered" => Ok(Self::Delivered),
            "failed" => Ok(Self::Failed),
            _ => Err(StoreError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("invalid video_jobs.callback_status `{s}`"),
            ))),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VideoJobRow {
    pub id: String,
    pub deployment_id: String,
    pub model: String,
    pub owner_key_id: Option<String>,
    pub status: VideoJobStatus,
    pub progress: Option<u8>,
    pub instance_generation: Option<i64>,
    pub lease_id: Option<String>,
    pub engine_job_id: Option<String>,
    pub error_code: Option<String>,
    pub error_message: Option<String>,
    pub reserved_artifact_bytes: u64,
    pub artifact_path: Option<String>,
    pub artifact_bytes: Option<u64>,
    pub artifact_sha256: Option<String>,
    pub artifact_content_type: Option<String>,
    pub callback_url: Option<String>,
    pub callback_status: Option<CallbackStatus>,
    pub callback_attempts: u32,
    pub callback_last_status_code: Option<u16>,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
    pub completed_at_ms: Option<i64>,
    pub expires_at_ms: Option<i64>,
}

#[derive(Debug, Clone)]
pub struct NewVideoJob {
    pub id: String,
    pub deployment_id: String,
    pub model: String,
    pub owner_key_id: Option<String>,
    pub reserved_artifact_bytes: u64,
    pub callback_url: Option<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum VideoJobError {
    #[error("video artifact storage quota exhausted")]
    StorageFull,
    #[error("video job not found")]
    NotFound,
    #[error(transparent)]
    Store(#[from] StoreError),
}

const SELECT_COLS: &str = "id, deployment_id, model, owner_key_id, status, progress, \
    instance_generation, lease_id, engine_job_id, error_code, error_message, \
    reserved_artifact_bytes, artifact_path, artifact_bytes, artifact_sha256, \
    artifact_content_type, callback_url, callback_status, callback_attempts, \
    callback_last_status_code, created_at_ms, updated_at_ms, completed_at_ms, expires_at_ms";

fn map_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<VideoJobRow> {
    let status_str: String = row.get(4)?;
    let status = VideoJobStatus::parse(&status_str).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(4, rusqlite::types::Type::Text, Box::new(e))
    })?;
    let progress: Option<i64> = row.get(5)?;
    let reserved: i64 = row.get(11)?;
    let artifact_bytes: Option<i64> = row.get(13)?;
    let callback_status: Option<String> = row.get(17)?;
    let callback_status = callback_status
        .map(|s| {
            CallbackStatus::parse(&s).map_err(|e| {
                rusqlite::Error::FromSqlConversionFailure(
                    17,
                    rusqlite::types::Type::Text,
                    Box::new(e),
                )
            })
        })
        .transpose()?;
    let callback_attempts: i64 = row.get(18)?;
    let callback_last_status_code: Option<i64> = row.get(19)?;
    Ok(VideoJobRow {
        id: row.get(0)?,
        deployment_id: row.get(1)?,
        model: row.get(2)?,
        owner_key_id: row.get(3)?,
        status,
        progress: progress.and_then(|v| u8::try_from(v).ok()),
        instance_generation: row.get(6)?,
        lease_id: row.get(7)?,
        engine_job_id: row.get(8)?,
        error_code: row.get(9)?,
        error_message: row.get(10)?,
        reserved_artifact_bytes: u64::try_from(reserved).unwrap_or(0),
        artifact_path: row.get(12)?,
        artifact_bytes: artifact_bytes.and_then(|v| u64::try_from(v).ok()),
        artifact_sha256: row.get(14)?,
        artifact_content_type: row.get(15)?,
        callback_url: row.get(16)?,
        callback_status,
        callback_attempts: u32::try_from(callback_attempts).unwrap_or(0),
        callback_last_status_code: callback_last_status_code.and_then(|v| u16::try_from(v).ok()),
        created_at_ms: row.get(20)?,
        updated_at_ms: row.get(21)?,
        completed_at_ms: row.get(22)?,
        expires_at_ms: row.get(23)?,
    })
}

fn sweep_expired_tx(tx: &Transaction<'_>, now_ms: i64) -> Result<Vec<String>, StoreError> {
    let mut stmt = tx.prepare(
        "SELECT id, artifact_path FROM video_jobs \
         WHERE status = 'completed' AND expires_at_ms IS NOT NULL AND expires_at_ms <= ?1",
    )?;
    let expired: Vec<(String, Option<String>)> = stmt
        .query_map([now_ms], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<Result<Vec<_>, _>>()?;
    drop(stmt);

    let mut paths = Vec::new();
    for (id, path) in expired {
        tx.execute(
            "UPDATE video_jobs \
             SET status = 'expired', reserved_artifact_bytes = 0, artifact_path = NULL, updated_at_ms = ?2 \
             WHERE id = ?1 AND status = 'completed'",
            params![id, now_ms],
        )?;
        if let Some(p) = path {
            paths.push(p);
        }
    }
    Ok(paths)
}

fn get_tx(tx: &Transaction<'_>, id: &str) -> Result<Option<VideoJobRow>, StoreError> {
    let sql = format!("SELECT {SELECT_COLS} FROM video_jobs WHERE id = ?1");
    Ok(tx.query_row(&sql, [id], map_row).optional()?)
}

impl Store {
    /// ADR 0053 §6: sweep expired artifacts, enforce aggregate quota, and insert
    /// a new queued video job in one immediate transaction. Returns the created
    /// job and any expired relative artifact paths the caller should unlink.
    pub fn reserve_and_create_video_job(
        &self,
        req: &NewVideoJob,
        max_total_bytes: u64,
        now_ms: i64,
    ) -> Result<(VideoJobRow, Vec<String>), VideoJobError> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)
            .map_err(StoreError::from)?;
        let expired_paths = sweep_expired_tx(&tx, now_ms)?;
        let current_reserved: i64 = tx
            .query_row(
                "SELECT COALESCE(SUM(reserved_artifact_bytes), 0) FROM video_jobs",
                [],
                |row| row.get(0),
            )
            .map_err(StoreError::from)?;
        let current_reserved = u64::try_from(current_reserved).unwrap_or(u64::MAX);
        if current_reserved
            .checked_add(req.reserved_artifact_bytes)
            .is_none_or(|total| total > max_total_bytes)
        {
            // Commit the sweep so expired rows release their quota even when full.
            tx.commit().map_err(StoreError::from)?;
            return Err(VideoJobError::StorageFull);
        }
        let callback_status = req
            .callback_url
            .as_ref()
            .map(|_| CallbackStatus::Pending.as_str());
        let reserved_i64 =
            i64::try_from(req.reserved_artifact_bytes).map_err(|_| VideoJobError::StorageFull)?;
        tx.execute(
            "INSERT INTO video_jobs ( \
                id, deployment_id, model, owner_key_id, status, progress, \
                reserved_artifact_bytes, callback_url, callback_status, callback_attempts, \
                created_at_ms, updated_at_ms \
             ) VALUES (?1, ?2, ?3, ?4, 'queued', 0, ?5, ?6, ?7, 0, ?8, ?8)",
            params![
                req.id,
                req.deployment_id,
                req.model,
                req.owner_key_id,
                reserved_i64,
                req.callback_url,
                callback_status,
                now_ms,
            ],
        )
        .map_err(StoreError::from)?;
        let row = get_tx(&tx, &req.id)?.ok_or(VideoJobError::NotFound)?;
        tx.commit().map_err(StoreError::from)?;
        Ok((row, expired_paths))
    }

    pub fn get_video_job(&self, id: &str) -> Result<Option<VideoJobRow>, StoreError> {
        let sql = format!("SELECT {SELECT_COLS} FROM video_jobs WHERE id = ?1");
        Ok(self.conn.query_row(&sql, [id], map_row).optional()?)
    }

    pub fn bind_video_job_dispatch(
        &self,
        id: &str,
        generation: i64,
        lease_id: &str,
        engine_job_id: &str,
        now_ms: i64,
    ) -> Result<(), StoreError> {
        self.conn.execute(
            "UPDATE video_jobs \
             SET status = 'in_progress', instance_generation = ?2, lease_id = ?3, \
                 engine_job_id = ?4, updated_at_ms = ?5 \
             WHERE id = ?1 AND status = 'queued'",
            params![id, generation, lease_id, engine_job_id, now_ms],
        )?;
        Ok(())
    }

    pub fn update_video_job_progress(
        &self,
        id: &str,
        progress: Option<u8>,
        now_ms: i64,
    ) -> Result<(), StoreError> {
        self.conn.execute(
            "UPDATE video_jobs SET progress = ?2, updated_at_ms = ?3 \
             WHERE id = ?1 AND status = 'in_progress'",
            params![id, progress.map(i64::from), now_ms],
        )?;
        Ok(())
    }

    /// ADR 0053 §6: record a verified staged artifact, shrink the quota
    /// reservation to the exact file size, and clear the GPU lease reference.
    #[allow(clippy::too_many_arguments)]
    pub fn complete_video_job_artifact(
        &self,
        id: &str,
        rel_path: &str,
        bytes: u64,
        sha256: &str,
        content_type: &str,
        expires_at_ms: i64,
        now_ms: i64,
    ) -> Result<Option<VideoJobRow>, StoreError> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let bytes_i64 = i64::try_from(bytes).unwrap_or(i64::MAX);
        tx.execute(
            "UPDATE video_jobs \
             SET status = 'completed', progress = 100, lease_id = NULL, \
                 reserved_artifact_bytes = ?2, artifact_path = ?3, artifact_bytes = ?2, \
                 artifact_sha256 = ?4, artifact_content_type = ?5, \
                 completed_at_ms = ?6, expires_at_ms = ?7, updated_at_ms = ?6 \
             WHERE id = ?1 AND status IN ('queued', 'in_progress')",
            params![
                id,
                bytes_i64,
                rel_path,
                sha256,
                content_type,
                now_ms,
                expires_at_ms
            ],
        )?;
        let row = get_tx(&tx, id)?;
        tx.commit()?;
        Ok(row)
    }

    pub fn fail_video_job(
        &self,
        id: &str,
        code: &str,
        message: &str,
        now_ms: i64,
    ) -> Result<Option<VideoJobRow>, StoreError> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        tx.execute(
            "UPDATE video_jobs \
             SET status = 'failed', lease_id = NULL, reserved_artifact_bytes = 0, \
                 error_code = ?2, error_message = ?3, completed_at_ms = ?4, updated_at_ms = ?4 \
             WHERE id = ?1 AND status IN ('queued', 'in_progress', 'cancelling')",
            params![id, code, message, now_ms],
        )?;
        let row = get_tx(&tx, id)?;
        tx.commit()?;
        Ok(row)
    }

    pub fn cancel_queued_video_job(
        &self,
        id: &str,
        now_ms: i64,
    ) -> Result<Option<VideoJobRow>, StoreError> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let changed = tx.execute(
            "UPDATE video_jobs \
             SET status = 'cancelled', lease_id = NULL, reserved_artifact_bytes = 0, \
                 completed_at_ms = ?2, updated_at_ms = ?2 \
             WHERE id = ?1 AND status = 'queued'",
            params![id, now_ms],
        )?;
        let row = if changed > 0 { get_tx(&tx, id)? } else { None };
        tx.commit()?;
        Ok(row)
    }

    pub fn mark_video_job_cancelling(
        &self,
        id: &str,
        now_ms: i64,
    ) -> Result<Option<VideoJobRow>, StoreError> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        tx.execute(
            "UPDATE video_jobs SET status = 'cancelling', updated_at_ms = ?2 \
             WHERE id = ?1 AND status = 'in_progress'",
            params![id, now_ms],
        )?;
        let row = get_tx(&tx, id)?;
        tx.commit()?;
        Ok(row)
    }

    pub fn finish_video_job_cancelled(
        &self,
        id: &str,
        now_ms: i64,
    ) -> Result<Option<VideoJobRow>, StoreError> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        tx.execute(
            "UPDATE video_jobs \
             SET status = 'cancelled', lease_id = NULL, reserved_artifact_bytes = 0, \
                 completed_at_ms = ?2, updated_at_ms = ?2 \
             WHERE id = ?1 AND status IN ('queued', 'in_progress', 'cancelling')",
            params![id, now_ms],
        )?;
        let row = get_tx(&tx, id)?;
        tx.commit()?;
        Ok(row)
    }

    /// ADR 0053 §3, §6: delete a completed job's staged artifact immediately
    /// and release its disk quota. Returns the updated row and the relative path
    /// to unlink from disk.
    pub fn delete_video_job_artifact(
        &self,
        id: &str,
        now_ms: i64,
    ) -> Result<Option<(VideoJobRow, Option<String>)>, StoreError> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let Some(existing) = get_tx(&tx, id)? else {
            tx.commit()?;
            return Ok(None);
        };
        let old_path = existing.artifact_path.clone();
        if existing.status == VideoJobStatus::Completed {
            tx.execute(
                "UPDATE video_jobs \
                 SET status = 'expired', reserved_artifact_bytes = 0, artifact_path = NULL, \
                     updated_at_ms = ?2 \
                 WHERE id = ?1 AND status = 'completed'",
                params![id, now_ms],
            )?;
        }
        let updated = get_tx(&tx, id)?.unwrap_or(existing);
        tx.commit()?;
        Ok(Some((updated, old_path)))
    }

    pub fn sweep_expired_video_jobs(&self, now_ms: i64) -> Result<Vec<String>, StoreError> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let paths = sweep_expired_tx(&tx, now_ms)?;
        tx.commit()?;
        Ok(paths)
    }

    pub fn update_video_callback_status(
        &self,
        id: &str,
        status: CallbackStatus,
        attempts: u32,
        last_status_code: Option<u16>,
        now_ms: i64,
    ) -> Result<(), StoreError> {
        self.conn.execute(
            "UPDATE video_jobs \
             SET callback_status = ?2, callback_attempts = ?3, \
                 callback_last_status_code = ?4, updated_at_ms = ?5 \
             WHERE id = ?1",
            params![
                id,
                status.as_str(),
                i64::from(attempts),
                last_status_code.map(i64::from),
                now_ms,
            ],
        )?;
        Ok(())
    }

    pub fn list_active_video_jobs(&self) -> Result<Vec<VideoJobRow>, StoreError> {
        let sql = format!(
            "SELECT {SELECT_COLS} FROM video_jobs \
             WHERE status IN ('queued', 'in_progress', 'cancelling') \
             ORDER BY created_at_ms ASC"
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt
            .query_map([], map_row)?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn video_storage_reserved_bytes(&self) -> Result<u64, StoreError> {
        let total: i64 = self.conn.query_row(
            "SELECT COALESCE(SUM(reserved_artifact_bytes), 0) FROM video_jobs",
            [],
            |row| row.get(0),
        )?;
        Ok(u64::try_from(total).unwrap_or(0))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn video_jobs_enforce_quota_shrink_on_completion_and_sweep_at_ttl() {
        let dir = TempDir::new().unwrap();
        let store = Store::open(&dir.path().join("state.db")).unwrap();

        let job1 = NewVideoJob {
            id: "vid_1".into(),
            deployment_id: "dep-1".into(),
            model: "vidu-mini".into(),
            owner_key_id: Some("ik_01".into()),
            reserved_artifact_bytes: 500,
            callback_url: None,
        };
        let (row1, expired) = store
            .reserve_and_create_video_job(&job1, 800, 1_000)
            .unwrap();
        assert!(expired.is_empty());
        assert_eq!(row1.status, VideoJobStatus::Queued);
        assert_eq!(store.video_storage_reserved_bytes().unwrap(), 500);

        // Second reservation of 500 exceeds 800 total quota -> StorageFull.
        let job2 = NewVideoJob {
            id: "vid_2".into(),
            ..job1.clone()
        };
        assert!(matches!(
            store.reserve_and_create_video_job(&job2, 800, 1_100),
            Err(VideoJobError::StorageFull)
        ));

        // Complete job1 at actual 120 bytes with expires_at_ms = 5_000.
        store
            .bind_video_job_dispatch("vid_1", 1, "lease-1", "eng-1", 1_200)
            .unwrap();
        let done = store
            .complete_video_job_artifact(
                "vid_1",
                "vid_1.mp4",
                120,
                "abcd",
                "video/mp4",
                5_000,
                2_000,
            )
            .unwrap()
            .unwrap();
        assert_eq!(done.status, VideoJobStatus::Completed);
        assert_eq!(done.artifact_bytes, Some(120));
        assert!(done.lease_id.is_none());
        assert_eq!(store.video_storage_reserved_bytes().unwrap(), 120);

        // Now job2 fits (120 + 500 = 620 <= 800).
        let (row2, _) = store
            .reserve_and_create_video_job(&job2, 800, 2_100)
            .unwrap();
        assert_eq!(row2.status, VideoJobStatus::Queued);

        // Sweeping at t=5_000 expires job1 and returns its path for unlinking.
        let paths = store.sweep_expired_video_jobs(5_000).unwrap();
        assert_eq!(paths, vec!["vid_1.mp4"]);
        assert_eq!(
            store.get_video_job("vid_1").unwrap().unwrap().status,
            VideoJobStatus::Expired
        );
        assert_eq!(store.video_storage_reserved_bytes().unwrap(), 500);
    }
}
