//! Durable jobs.
//!
//! A job is recorded before anything runs. Workers claim queued jobs one
//! statement at a time, and never two running jobs on the same resource, so
//! operations on one image or client are serialized. A repeat submission with
//! the same actor, kind and idempotency key returns the original job when the
//! request is the same, and is refused when it differs.

use std::collections::HashMap;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sqlx::sqlite::SqliteRow;
use sqlx::{Row, SqlitePool};
use tokio::sync::Notify;
use uuid::Uuid;

use super::catalog::NOW;
use crate::db::StoreError;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum JobState {
    Queued,
    Running,
    Succeeded,
    Failed,
    Cancelled,
}

impl JobState {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Running => "running",
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }

    fn from_db(s: &str) -> Result<Self, StoreError> {
        Ok(match s {
            "queued" => Self::Queued,
            "running" => Self::Running,
            "succeeded" => Self::Succeeded,
            "failed" => Self::Failed,
            "cancelled" => Self::Cancelled,
            other => return Err(StoreError::Corrupt(format!("unknown job state {other:?}"))),
        })
    }

    pub const fn is_terminal(self) -> bool {
        matches!(self, Self::Succeeded | Self::Failed | Self::Cancelled)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Job {
    pub id: Uuid,
    pub kind: String,
    pub state: JobState,
    pub attempt: i64,
    pub progress_done: i64,
    pub progress_total: i64,
    pub error_code: Option<String>,
    pub error_message: Option<String>,
    pub actor: String,
    pub correlation_id: String,
    pub idempotency_key: Option<String>,
    pub resource: String,
    pub payload: serde_json::Value,
    pub result: Option<serde_json::Value>,
    pub cancel_requested: bool,
    /// A scheduled job does not start before this UTC time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub not_before: Option<String>,
    pub created_at: String,
    pub started_at: Option<String>,
    pub finished_at: Option<String>,
}

const JOB_COLUMNS: &str = "id, kind, state, attempt, progress_done, progress_total, error_code, \
    error_message, actor, correlation_id, idempotency_key, fingerprint, resource, payload, \
    result, cancel_requested, not_before, created_at, started_at, finished_at";

fn job_from_row(row: &SqliteRow) -> Result<Job, StoreError> {
    let id: String = row.try_get("id")?;
    let state: String = row.try_get("state")?;
    let payload: String = row.try_get("payload")?;
    let result: Option<String> = row.try_get("result")?;
    let cancel: i64 = row.try_get("cancel_requested")?;
    let json = |s: &str| {
        serde_json::from_str(s).map_err(|e| StoreError::Corrupt(format!("job {id}: {e}")))
    };
    Ok(Job {
        id: id
            .parse()
            .map_err(|_| StoreError::Corrupt(format!("invalid job id {id:?}")))?,
        kind: row.try_get("kind")?,
        state: JobState::from_db(&state)?,
        attempt: row.try_get("attempt")?,
        progress_done: row.try_get("progress_done")?,
        progress_total: row.try_get("progress_total")?,
        error_code: row.try_get("error_code")?,
        error_message: row.try_get("error_message")?,
        actor: row.try_get("actor")?,
        correlation_id: row.try_get("correlation_id")?,
        idempotency_key: row.try_get("idempotency_key")?,
        resource: row.try_get("resource")?,
        payload: json(&payload)?,
        result: result.as_deref().map(json).transpose()?,
        cancel_requested: cancel != 0,
        not_before: row.try_get("not_before")?,
        created_at: row.try_get("created_at")?,
        started_at: row.try_get("started_at")?,
        finished_at: row.try_get("finished_at")?,
    })
}

/// A job to record.
pub struct JobSpec<'a> {
    pub kind: &'static str,
    /// What the job acts on, e.g. `image:<id>` or `client:<id>`. Jobs on the
    /// same resource run one at a time.
    pub resource: String,
    pub payload: serde_json::Value,
    pub actor: &'a str,
    pub correlation_id: &'a str,
    pub idempotency_key: Option<&'a str>,
    /// Normalized UTC time (`%Y-%m-%dT%H:%M:%fZ`) before which the job does
    /// not start.
    pub not_before: Option<String>,
}

impl JobSpec<'_> {
    /// SHA-256 of kind, resource, the canonical (sorted-key) payload and, for
    /// a scheduled job, its start time.
    pub fn fingerprint(&self) -> String {
        let mut h = Sha256::new();
        h.update(self.kind.as_bytes());
        h.update([0]);
        h.update(self.resource.as_bytes());
        h.update([0]);
        h.update(self.payload.to_string().as_bytes());
        if let Some(at) = &self.not_before {
            h.update([0]);
            h.update(at.as_bytes());
        }
        h.finalize().iter().map(|b| format!("{b:02x}")).collect()
    }
}

#[derive(Debug)]
pub enum Submitted {
    Created(Job),
    /// Same key and the same request: the original job.
    Replayed(Job),
}

#[derive(Debug, thiserror::Error)]
pub enum SubmitError {
    #[error("idempotency key {0:?} was already used for a different request")]
    Conflict(String),
    #[error(transparent)]
    Store(#[from] StoreError),
}

impl From<sqlx::Error> for SubmitError {
    fn from(err: sqlx::Error) -> Self {
        Self::Store(err.into())
    }
}

/// How a job ended.
pub enum Outcome {
    Succeeded(serde_json::Value),
    Failed { code: String, message: String },
    Cancelled { message: String },
}

pub struct Jobs {
    pool: SqlitePool,
    /// Wakes workers when a job is queued.
    pub(crate) queued: Notify,
    /// Wakes waiters when any job changes state.
    changed: Notify,
    cancels: Mutex<HashMap<Uuid, Arc<AtomicBool>>>,
}

impl Jobs {
    pub fn new(pool: SqlitePool) -> Self {
        Self {
            pool,
            queued: Notify::new(),
            changed: Notify::new(),
            cancels: Mutex::new(HashMap::new()),
        }
    }

    async fn by_key(
        &self,
        spec: &JobSpec<'_>,
        key: &str,
    ) -> Result<Option<(Job, String)>, StoreError> {
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT {JOB_COLUMNS} FROM jobs WHERE actor = ?1 AND kind = ?2 AND idempotency_key = ?3"
        )))
        .bind(spec.actor)
        .bind(spec.kind)
        .bind(key)
        .fetch_optional(&self.pool)
        .await?;
        row.map(|r| Ok((job_from_row(&r)?, r.try_get("fingerprint")?)))
            .transpose()
    }

    pub async fn submit(&self, spec: JobSpec<'_>) -> Result<Submitted, SubmitError> {
        let fingerprint = spec.fingerprint();
        let replay = |job: Job, stored: String| {
            if stored == fingerprint {
                Ok(Submitted::Replayed(job))
            } else {
                Err(SubmitError::Conflict(
                    job.idempotency_key.unwrap_or_default(),
                ))
            }
        };
        if let Some(key) = spec.idempotency_key {
            if let Some((job, stored)) = self.by_key(&spec, key).await? {
                return replay(job, stored);
            }
        }
        let inserted = sqlx::query(sqlx::AssertSqlSafe(format!(
            "INSERT INTO jobs (id, kind, actor, correlation_id, idempotency_key, fingerprint, \
                               resource, payload, not_before) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9) RETURNING {JOB_COLUMNS}"
        )))
        .bind(Uuid::new_v4().to_string())
        .bind(spec.kind)
        .bind(spec.actor)
        .bind(spec.correlation_id)
        .bind(spec.idempotency_key)
        .bind(&fingerprint)
        .bind(&spec.resource)
        .bind(spec.payload.to_string())
        .bind(spec.not_before.as_deref())
        .fetch_one(&self.pool)
        .await;
        match inserted {
            Ok(row) => {
                let job = job_from_row(&row)?;
                self.queued.notify_waiters();
                self.queued.notify_one();
                self.changed.notify_waiters();
                Ok(Submitted::Created(job))
            }
            // A concurrent submission with the same key won the insert.
            Err(sqlx::Error::Database(db)) if db.is_unique_violation() => {
                let key = spec.idempotency_key.unwrap_or_default();
                match self.by_key(&spec, key).await? {
                    Some((job, stored)) => replay(job, stored),
                    None => Err(SubmitError::Conflict(key.to_owned())),
                }
            }
            Err(err) => Err(err.into()),
        }
    }

    /// Claims the oldest queued job that is due and whose resource has no
    /// running job.
    pub async fn claim(&self) -> Result<Option<Job>, StoreError> {
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE jobs SET state = 'running', started_at = {NOW} \
             WHERE id = (SELECT j.id FROM jobs j \
                         WHERE j.state = 'queued' \
                           AND (j.not_before IS NULL OR j.not_before <= {NOW}) \
                           AND NOT EXISTS (SELECT 1 FROM jobs r \
                                           WHERE r.state = 'running' AND r.resource = j.resource) \
                         ORDER BY j.created_at, j.rowid LIMIT 1) \
               AND state = 'queued' \
             RETURNING {JOB_COLUMNS}"
        )))
        .fetch_optional(&self.pool)
        .await?;
        let job = row.as_ref().map(job_from_row).transpose()?;
        if job.is_some() {
            self.changed.notify_waiters();
        }
        Ok(job)
    }

    pub fn cancel_flag(&self, id: Uuid) -> Arc<AtomicBool> {
        self.cancels
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(id)
            .or_default()
            .clone()
    }

    fn drop_cancel_flag(&self, id: Uuid) {
        self.cancels
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&id);
    }

    pub async fn set_progress(&self, id: Uuid, done: u64, total: u64) -> Result<(), StoreError> {
        sqlx::query("UPDATE jobs SET progress_done = ?2, progress_total = ?3 WHERE id = ?1")
            .bind(id.to_string())
            .bind(i64::try_from(done).unwrap_or(i64::MAX))
            .bind(i64::try_from(total).unwrap_or(i64::MAX))
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Records partial results while running (for example the draft version
    /// an import created), so recovery can find them.
    pub async fn set_result(&self, id: Uuid, result: &serde_json::Value) -> Result<(), StoreError> {
        sqlx::query("UPDATE jobs SET result = ?2 WHERE id = ?1")
            .bind(id.to_string())
            .bind(result.to_string())
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn finish(&self, id: Uuid, outcome: Outcome) -> Result<Job, StoreError> {
        let (state, result, code, message) = match outcome {
            Outcome::Succeeded(result) => ("succeeded", Some(result.to_string()), None, None),
            Outcome::Failed { code, message } => ("failed", None, Some(code), Some(message)),
            Outcome::Cancelled { message } => (
                "cancelled",
                None,
                Some("cancelled".to_owned()),
                Some(message),
            ),
        };
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE jobs SET state = ?2, result = coalesce(?3, result), error_code = ?4, \
                             error_message = ?5, finished_at = {NOW} \
             WHERE id = ?1 RETURNING {JOB_COLUMNS}"
        )))
        .bind(id.to_string())
        .bind(state)
        .bind(result)
        .bind(code)
        .bind(message)
        .fetch_one(&self.pool)
        .await?;
        self.drop_cancel_flag(id);
        self.changed.notify_waiters();
        // A finished job may unblock another on the same resource.
        self.queued.notify_waiters();
        job_from_row(&row)
    }

    pub async fn get(&self, id: Uuid) -> Result<Option<Job>, StoreError> {
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT {JOB_COLUMNS} FROM jobs WHERE id = ?1"
        )))
        .bind(id.to_string())
        .fetch_optional(&self.pool)
        .await?;
        row.as_ref().map(job_from_row).transpose()
    }

    /// Newest first.
    pub async fn list(&self, limit: i64) -> Result<Vec<Job>, StoreError> {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT {JOB_COLUMNS} FROM jobs ORDER BY created_at DESC, rowid DESC LIMIT ?1"
        )))
        .bind(limit)
        .fetch_all(&self.pool)
        .await?
        .iter()
        .map(job_from_row)
        .collect()
    }

    /// Normalizes an operator-supplied time (`YYYY-MM-DDTHH:MM[:SS[.fff]]`
    /// with `Z` or `±HH:MM`) to UTC, and says whether it is in the future.
    /// `None` when SQLite cannot read it.
    pub async fn normalize_time(&self, at: &str) -> Result<Option<(String, bool)>, StoreError> {
        let row: (Option<String>, Option<i64>) = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT strftime('%Y-%m-%dT%H:%M:%fZ', ?1), strftime('%Y-%m-%dT%H:%M:%fZ', ?1) > {NOW}"
        )))
        .bind(at)
        .fetch_one(&self.pool)
        .await?;
        Ok(row.0.map(|t| (t, row.1 == Some(1))))
    }

    pub async fn running_count(&self) -> Result<i64, StoreError> {
        Ok(
            sqlx::query_scalar("SELECT count(*) FROM jobs WHERE state = 'running'")
                .fetch_one(&self.pool)
                .await?,
        )
    }

    /// Queued or running jobs on `resource`.
    pub async fn active_on(&self, resource: &str) -> Result<Vec<Job>, StoreError> {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT {JOB_COLUMNS} FROM jobs \
             WHERE resource = ?1 AND state IN ('queued', 'running') ORDER BY created_at"
        )))
        .bind(resource)
        .fetch_all(&self.pool)
        .await?
        .iter()
        .map(job_from_row)
        .collect()
    }

    /// Waits until the job is terminal or `timeout` passes.
    pub async fn wait(&self, id: Uuid, timeout: Duration) -> Result<Option<Job>, StoreError> {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let changed = self.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            let job = self.get(id).await?;
            match &job {
                Some(j) if !j.state.is_terminal() => {}
                _ => return Ok(job),
            }
            // Progress updates do not notify; re-check at least every 250 ms.
            let tick = tokio::time::Instant::now() + Duration::from_millis(250);
            if tokio::time::timeout_at(deadline.min(tick), changed)
                .await
                .is_err()
                && tokio::time::Instant::now() >= deadline
            {
                return Ok(job);
            }
        }
    }

    /// Cancels a queued job at once, or asks a running one to stop. A running
    /// job that already changed backend state reconciles before it records
    /// its outcome.
    pub async fn cancel(&self, id: Uuid) -> Result<Option<Job>, StoreError> {
        let queued = sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE jobs SET state = 'cancelled', cancel_requested = 1, error_code = 'cancelled', \
                             error_message = 'cancelled before it started', finished_at = {NOW} \
             WHERE id = ?1 AND state = 'queued' RETURNING {JOB_COLUMNS}"
        )))
        .bind(id.to_string())
        .fetch_optional(&self.pool)
        .await?;
        if let Some(row) = queued {
            self.changed.notify_waiters();
            return Ok(Some(job_from_row(&row)?));
        }
        let running = sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE jobs SET cancel_requested = 1 WHERE id = ?1 AND state = 'running' \
             RETURNING {JOB_COLUMNS}"
        )))
        .bind(id.to_string())
        .fetch_optional(&self.pool)
        .await?;
        if running.is_some() {
            self.cancel_flag(id)
                .store(true, std::sync::atomic::Ordering::SeqCst);
        }
        self.get(id).await
    }

    /// At startup: jobs left `running` by a previous process failed. Their
    /// resources are reconciled by the caller.
    pub async fn fail_interrupted(&self) -> Result<Vec<Job>, StoreError> {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE jobs SET state = 'failed', error_code = 'interrupted', \
                             error_message = 'diskora-server stopped while this job was running; \
                                              its resources were reconciled at the next start', \
                             finished_at = {NOW} \
             WHERE state = 'running' RETURNING {JOB_COLUMNS}"
        )))
        .fetch_all(&self.pool)
        .await?
        .iter()
        .map(job_from_row)
        .collect()
    }
}
