//! Health alerts.
//!
//! The server runs Diskora Doctor every `alerts.interval_seconds`. A check
//! that turns `warn` or `fail` opens an alert, keyed by the check's ID; the
//! alert stays open (with its latest summary and severity) until the check
//! passes again, when it is resolved. Operators can acknowledge an alert,
//! which records who saw it but does not close it.
//!
//! Openings and resolutions are published as `alert` events and, when
//! `alerts.webhook_url` is set, POSTed there as JSON. Webhook delivery is
//! best effort: three attempts, five seconds each, and it never delays the
//! evaluation.

use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use sqlx::sqlite::SqliteRow;
use sqlx::{Row, SqlitePool};
use uuid::Uuid;

use crate::db::StoreError;
use crate::doctor::{Report, Status};
use crate::events::EventBus;
use crate::storage::catalog::NOW;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Alert {
    pub id: Uuid,
    /// The Doctor check that raised it.
    pub key: String,
    /// `warn` or `fail`.
    pub severity: String,
    pub summary: String,
    pub remedy: Option<String>,
    pub opened_at: String,
    pub last_seen_at: String,
    pub resolved_at: Option<String>,
    pub acknowledged_at: Option<String>,
    pub acknowledged_by: Option<String>,
}

const COLUMNS: &str = "id, key, severity, summary, remedy, opened_at, last_seen_at, \
    resolved_at, acknowledged_at, acknowledged_by";

fn from_row(row: &SqliteRow) -> Result<Alert, StoreError> {
    let id: String = row.try_get("id")?;
    Ok(Alert {
        id: id
            .parse()
            .map_err(|_| StoreError::Corrupt(format!("alert id {id:?}")))?,
        key: row.try_get("key")?,
        severity: row.try_get("severity")?,
        summary: row.try_get("summary")?,
        remedy: row.try_get("remedy")?,
        opened_at: row.try_get("opened_at")?,
        last_seen_at: row.try_get("last_seen_at")?,
        resolved_at: row.try_get("resolved_at")?,
        acknowledged_at: row.try_get("acknowledged_at")?,
        acknowledged_by: row.try_get("acknowledged_by")?,
    })
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Evaluation {
    pub opened: usize,
    pub updated: usize,
    pub resolved: usize,
}

#[derive(Debug, thiserror::Error)]
pub enum AlertError {
    #[error("alert not found")]
    NotFound,
    #[error(transparent)]
    Store(#[from] StoreError),
}

/// Where alert notifications go.
pub struct Webhook {
    client: reqwest::Client,
    url: String,
}

impl Webhook {
    /// `ca_file`: trust only this PEM certificate or CA for an `https://`
    /// URL. Without it, the operating system's trust store is used.
    pub fn new(url: &str, ca_file: Option<&std::path::Path>) -> Result<Self, String> {
        let mut builder = reqwest::Client::builder()
            .timeout(Duration::from_secs(5))
            .user_agent(concat!("diskora/", env!("CARGO_PKG_VERSION")));
        if let Some(ca) = ca_file {
            let pem = std::fs::read(ca).map_err(|e| format!("{}: {e}", ca.display()))?;
            for cert in reqwest::Certificate::from_pem_bundle(&pem).map_err(|e| e.to_string())? {
                builder = builder.add_root_certificate(cert);
            }
            builder = builder.tls_built_in_root_certs(false);
        }
        Ok(Self {
            client: builder.build().map_err(|e| e.to_string())?,
            url: url.to_owned(),
        })
    }

    async fn deliver(&self, body: serde_json::Value) {
        for attempt in 1..=3u32 {
            match self.client.post(&self.url).json(&body).send().await {
                Ok(r) if r.status().is_success() => return,
                Ok(r) => {
                    tracing::warn!(status = %r.status(), attempt, "alert webhook refused the notification")
                }
                Err(err) => tracing::warn!(error = %err, attempt, "alert webhook unreachable"),
            }
            tokio::time::sleep(Duration::from_secs(u64::from(attempt) * 2)).await;
        }
        tracing::error!("alert notification not delivered after 3 attempts");
    }
}

pub struct AlertService {
    pool: SqlitePool,
    events: Arc<EventBus>,
    webhook: Option<Arc<Webhook>>,
}

impl AlertService {
    pub fn new(pool: SqlitePool, events: Arc<EventBus>, webhook: Option<Webhook>) -> Arc<Self> {
        Arc::new(Self {
            pool,
            events,
            webhook: webhook.map(Arc::new),
        })
    }

    fn notify(&self, event: &'static str, alert: &Alert) {
        self.events
            .publish("alert", alert.id, event, Some(alert.key.clone()));
        if let Some(webhook) = &self.webhook {
            let webhook = webhook.clone();
            let body = serde_json::json!({
                "source": "diskora",
                "event": event,
                "alert": alert,
            });
            tokio::spawn(async move { webhook.deliver(body).await });
        }
    }

    /// Opens, updates and resolves alerts from a Doctor report.
    pub async fn evaluate(&self, report: &Report) -> Result<Evaluation, StoreError> {
        let mut result = Evaluation::default();
        let open = self.list(true).await?;
        for check in &report.checks {
            let severity = match check.status {
                Status::Warn => "warn",
                Status::Fail => "fail",
                Status::Ok | Status::Skip => {
                    if let Some(alert) = open.iter().find(|a| a.key == check.id) {
                        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
                            "UPDATE alerts SET resolved_at = {NOW} \
                             WHERE id = ?1 AND resolved_at IS NULL RETURNING {COLUMNS}"
                        )))
                        .bind(alert.id.to_string())
                        .fetch_optional(&self.pool)
                        .await?;
                        if let Some(row) = row {
                            let resolved = from_row(&row)?;
                            tracing::info!(key = %resolved.key, "alert resolved");
                            self.notify("resolved", &resolved);
                            result.resolved += 1;
                        }
                    }
                    continue;
                }
            };
            match open.iter().find(|a| a.key == check.id) {
                Some(alert) => {
                    let changed = alert.severity != severity || alert.summary != check.summary;
                    sqlx::query(sqlx::AssertSqlSafe(format!(
                        "UPDATE alerts SET severity = ?2, summary = ?3, remedy = ?4, \
                           last_seen_at = {NOW} WHERE id = ?1"
                    )))
                    .bind(alert.id.to_string())
                    .bind(severity)
                    .bind(&check.summary)
                    .bind(check.remedy.as_deref())
                    .execute(&self.pool)
                    .await?;
                    if changed {
                        result.updated += 1;
                    }
                }
                None => {
                    let row = sqlx::query(sqlx::AssertSqlSafe(format!(
                        "INSERT INTO alerts (id, key, severity, summary, remedy) \
                         VALUES (?1, ?2, ?3, ?4, ?5) RETURNING {COLUMNS}"
                    )))
                    .bind(Uuid::new_v4().to_string())
                    .bind(&check.id)
                    .bind(severity)
                    .bind(&check.summary)
                    .bind(check.remedy.as_deref())
                    .fetch_one(&self.pool)
                    .await?;
                    let opened = from_row(&row)?;
                    tracing::warn!(key = %opened.key, severity, summary = %opened.summary, "alert opened");
                    self.notify("opened", &opened);
                    result.opened += 1;
                }
            }
        }
        Ok(result)
    }

    /// Newest first. `open_only`: unresolved alerts only.
    pub async fn list(&self, open_only: bool) -> Result<Vec<Alert>, StoreError> {
        let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT {COLUMNS} FROM alerts WHERE ?1 = 0 OR resolved_at IS NULL \
             ORDER BY opened_at DESC LIMIT 500"
        )))
        .bind(i64::from(open_only))
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(from_row).collect()
    }

    /// Records that `actor` has seen the alert. Repeating keeps the first.
    pub async fn acknowledge(&self, id: Uuid, actor: &str) -> Result<Alert, AlertError> {
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE alerts SET acknowledged_at = coalesce(acknowledged_at, {NOW}), \
               acknowledged_by = coalesce(acknowledged_by, ?2) WHERE id = ?1 RETURNING {COLUMNS}"
        )))
        .bind(id.to_string())
        .bind(actor)
        .fetch_optional(&self.pool)
        .await
        .map_err(StoreError::from)?;
        let alert = row
            .as_ref()
            .map(from_row)
            .transpose()?
            .ok_or(AlertError::NotFound)?;
        self.events
            .publish("alert", alert.id, "acknowledged", Some(alert.key.clone()));
        Ok(alert)
    }
}
