//! Diskora Doctor: read-only checks of the running service, each with a
//! status and, when something is wrong, what to do about it.
//!
//! Nothing here changes state. A check that cannot run (storage disabled,
//! helper unreachable) says so instead of passing.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sqlx::Row;

use crate::api::{AdminState, BootReadiness};
use crate::storage::catalog::SessionState;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    /// Not applicable with this configuration.
    Skip,
    Ok,
    Warn,
    Fail,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Check {
    /// Stable identifier, e.g. `catalog.integrity`.
    pub id: String,
    pub status: Status,
    pub summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remedy: Option<String>,
}

impl Check {
    fn new(id: &str, status: Status, summary: impl Into<String>) -> Self {
        Self {
            id: id.to_owned(),
            status,
            summary: summary.into(),
            remedy: None,
        }
    }

    fn remedy(mut self, remedy: impl Into<String>) -> Self {
        self.remedy = Some(remedy.into());
        self
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Report {
    /// The worst status among the checks (`skip` counts as `ok`).
    pub status: Status,
    pub version: String,
    pub checks: Vec<Check>,
}

/// Share of a threshold at which pool usage starts to warn.
const POOL_WARN_SHARE: f64 = 0.9;
/// A job running longer than this is reported.
const LONG_RUNNING_SECONDS: i64 = 3600;

pub async fn run(state: &AdminState) -> Report {
    let mut checks = Vec::new();
    checks.push(catalog_integrity(state).await);
    checks.push(boot(state));
    checks.extend(storage(state).await);
    checks.extend(jobs(state).await);
    checks.push(agents(state).await);
    checks.push(operators(state).await);
    checks.push(backup(state).await);
    let status = checks
        .iter()
        .map(|c| c.status)
        .max()
        .unwrap_or(Status::Ok)
        .max(Status::Ok);
    Report {
        status,
        version: env!("CARGO_PKG_VERSION").to_owned(),
        checks,
    }
}

async fn catalog_integrity(state: &AdminState) -> Check {
    let result: Result<Vec<String>, sqlx::Error> = sqlx::query_scalar("PRAGMA quick_check")
        .fetch_all(state.store.pool())
        .await;
    match result {
        Ok(rows) if rows == ["ok"] => {
            Check::new("catalog.integrity", Status::Ok, "SQLite quick_check passed")
        }
        Ok(rows) => Check::new(
            "catalog.integrity",
            Status::Fail,
            format!("SQLite quick_check reported: {}", rows.join("; ")),
        )
        .remedy("stop the service, keep a copy of the catalog, and restore it from a backup"),
        Err(err) => Check::new(
            "catalog.integrity",
            Status::Fail,
            format!("cannot query the catalog: {err}"),
        )
        .remedy("check that the catalog file and its directory are readable by the service"),
    }
}

fn boot(state: &AdminState) -> Check {
    match state.boot.as_ref() {
        BootReadiness::Disabled => Check::new(
            "boot.listener",
            Status::Skip,
            "boot services are disabled (boot.mode = \"disabled\")",
        ),
        BootReadiness::Ready => Check::new(
            "boot.listener",
            Status::Ok,
            "boot listener is serving with verified artifacts",
        ),
        BootReadiness::Unavailable(reason) => Check::new(
            "boot.listener",
            Status::Fail,
            format!("boot is enabled but not serving: {reason}"),
        )
        .remedy("fix the boot configuration or artifact checksums, then restart diskora-server"),
    }
}

async fn storage(state: &AdminState) -> Vec<Check> {
    let Some(service) = &state.storage else {
        return vec![Check::new(
            "storage.helper",
            Status::Skip,
            "no [storage] section is configured",
        )];
    };
    let mut checks = Vec::new();
    match service.storage.pool_status().await {
        Err(err) => {
            checks.push(
                Check::new(
                    "storage.helper",
                    Status::Fail,
                    format!("the storage helper did not answer: {err}"),
                )
                .remedy(
                    "check `systemctl status diskora-helper` and that the server's UID is in \
                     the helper's allowed_uids",
                ),
            );
            return checks;
        }
        Ok(pool) => {
            checks.push(Check::new(
                "storage.helper",
                Status::Ok,
                format!(
                    "helper answered for {}/{}",
                    pool.volume_group, pool.thin_pool
                ),
            ));
            let c = &service.config;
            for (id, used, limit) in [
                ("storage.pool.data", pool.data_percent, c.max_data_percent),
                (
                    "storage.pool.metadata",
                    pool.metadata_percent,
                    c.max_metadata_percent,
                ),
            ] {
                let check = if used >= limit {
                    Check::new(
                        id,
                        Status::Fail,
                        format!("{used:.1}% used, at or over the {limit:.1}% limit: new sessions, imports and snapshots are refused"),
                    )
                    .remedy("retire unused image versions, delete snapshots, reset idle persistent clients, or extend the thin pool")
                } else if used >= limit * POOL_WARN_SHARE {
                    Check::new(
                        id,
                        Status::Warn,
                        format!("{used:.1}% used, near the {limit:.1}% limit"),
                    )
                    .remedy("plan space before the limit is reached")
                } else {
                    Check::new(
                        id,
                        Status::Ok,
                        format!("{used:.1}% used of a {limit:.1}% limit"),
                    )
                };
                checks.push(check);
            }
        }
    }

    match service.storage.cache_status().await {
        Ok(cache) if !cache.configured => {
            checks.push(Check::new(
                "storage.cache",
                Status::Skip,
                "no read cache is configured",
            ));
        }
        Ok(cache) if !cache.attached => {
            checks.push(Check::new(
                "storage.cache",
                Status::Ok,
                "read cache is configured and detached",
            ));
        }
        Ok(cache) => {
            let mode = cache.mode.clone().unwrap_or_default();
            let dirty = cache.dirty_blocks.unwrap_or(0);
            if mode != "writethrough" || dirty > 0 {
                checks.push(
                    Check::new(
                        "storage.cache",
                        Status::Fail,
                        format!("read cache is attached in mode {mode:?} with {dirty} dirty blocks; only writethrough with none is supported"),
                    )
                    .remedy("detach the cache with `diskora storage cache detach` and inspect the LVM cache"),
                );
            } else {
                checks.push(Check::new(
                    "storage.cache",
                    Status::Ok,
                    "read cache attached in writethrough mode, no dirty blocks",
                ));
            }
        }
        Err(err) => checks.push(Check::new(
            "storage.cache",
            Status::Warn,
            format!("cannot read cache status: {err}"),
        )),
    }

    let unknown_sessions = service.catalog.live_sessions().await.map(|s| {
        s.iter()
            .filter(|s| s.state == SessionState::Unknown)
            .count()
    });
    let unknown_disks = service.catalog.all_live_game_disks().await.map(|d| {
        d.iter()
            .filter(|d| d.state == SessionState::Unknown)
            .count()
    });
    match (unknown_sessions, unknown_disks) {
        (Ok(0), Ok(0)) => checks.push(Check::new(
            "storage.unknown",
            Status::Ok,
            "no sessions or game disks in an unknown state",
        )),
        (Ok(s), Ok(g)) => checks.push(
            Check::new(
                "storage.unknown",
                Status::Warn,
                format!("{s} sessions and {g} game disks are in an unknown state and left in place"),
            )
            .remedy("inspect them, then `diskora storage recover <id> adopt|forget` or `diskora games recover`"),
        ),
        (Err(err), _) | (_, Err(err)) => checks.push(Check::new(
            "storage.unknown",
            Status::Fail,
            format!("cannot list sessions: {err}"),
        )),
    }

    match service.orphans().await {
        Ok(orphans) if orphans.is_empty() => checks.push(Check::new(
            "storage.orphans",
            Status::Ok,
            "every Diskora volume in the pool is in the catalog",
        )),
        Ok(orphans) => checks.push(
            Check::new(
                "storage.orphans",
                Status::Warn,
                format!(
                    "{} Diskora-named volumes are not in the catalog: {}",
                    orphans.len(),
                    orphans
                        .iter()
                        .take(5)
                        .map(|v| v.name.to_string())
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
            )
            .remedy(
                "run `diskora storage reconcile`; volumes it cannot place stay for manual review",
            ),
        ),
        Err(err) => checks.push(Check::new(
            "storage.orphans",
            Status::Warn,
            format!("cannot list volumes: {err}"),
        )),
    }
    checks
}

async fn jobs(state: &AdminState) -> Vec<Check> {
    let pool = state.store.pool();
    let failed: Result<i64, _> = sqlx::query_scalar(
        "SELECT count(*) FROM jobs WHERE state = 'failed' \
         AND finished_at > strftime('%Y-%m-%dT%H:%M:%fZ', 'now', '-1 day')",
    )
    .fetch_one(pool)
    .await;
    let long: Result<Vec<String>, _> = sqlx::query(
        "SELECT kind FROM jobs WHERE state = 'running' \
         AND (julianday('now') - julianday(started_at)) * 86400 > ?1",
    )
    .bind(LONG_RUNNING_SECONDS)
    .fetch_all(pool)
    .await
    .map(|rows| rows.iter().filter_map(|r| r.try_get("kind").ok()).collect());
    let mut checks = Vec::new();
    checks.push(match failed {
        Ok(0) => Check::new("jobs.failed", Status::Ok, "no job failed in the last 24 hours"),
        Ok(n) => Check::new(
            "jobs.failed",
            Status::Warn,
            format!("{n} jobs failed in the last 24 hours"),
        )
        .remedy("read their error codes with `diskora jobs list` and the audit trail of each correlation ID"),
        Err(err) => Check::new("jobs.failed", Status::Fail, format!("cannot read jobs: {err}")),
    });
    checks.push(match long {
        Ok(kinds) if kinds.is_empty() => Check::new(
            "jobs.long_running",
            Status::Ok,
            "no job has been running for more than an hour",
        ),
        Ok(kinds) => Check::new(
            "jobs.long_running",
            Status::Warn,
            format!("running for over an hour: {}", kinds.join(", ")),
        )
        .remedy("large imports can take this long; otherwise cancel the job and check the helper"),
        Err(err) => Check::new(
            "jobs.long_running",
            Status::Fail,
            format!("cannot read jobs: {err}"),
        ),
    });
    checks
}

async fn agents(state: &AdminState) -> Check {
    match state.fleet.fleet().await {
        Err(err) => Check::new(
            "fleet.agents",
            Status::Fail,
            format!("cannot read agents: {err}"),
        ),
        Ok(entries) => {
            let with_agent: Vec<_> = entries
                .iter()
                .filter(|e| e.agent_credential_issued_at.is_some())
                .collect();
            if with_agent.is_empty() {
                return Check::new(
                    "fleet.agents",
                    Status::Skip,
                    "no agent credentials are issued",
                );
            }
            let silent: Vec<_> = with_agent.iter().filter(|e| !e.online).collect();
            if silent.is_empty() {
                Check::new(
                    "fleet.agents",
                    Status::Ok,
                    format!("all {} agents reported recently", with_agent.len()),
                )
            } else {
                Check::new(
                    "fleet.agents",
                    Status::Warn,
                    format!(
                        "{} of {} agents have not reported recently: {}",
                        silent.len(),
                        with_agent.len(),
                        silent
                            .iter()
                            .take(5)
                            .map(|e| e.mac.to_string())
                            .collect::<Vec<_>>()
                            .join(", ")
                    ),
                )
                .remedy("a powered-off client is expected to be silent; otherwise check the agent service and its server URL")
            }
        }
    }
}

async fn operators(state: &AdminState) -> Check {
    let soon: Result<Vec<String>, _> = sqlx::query_scalar(
        "SELECT name FROM operators WHERE revoked_at IS NULL AND expires_at IS NOT NULL \
         AND expires_at < strftime('%Y-%m-%dT%H:%M:%fZ', 'now', '+7 days') ORDER BY name",
    )
    .fetch_all(state.store.pool())
    .await;
    match soon {
        Ok(names) if names.is_empty() => Check::new(
            "access.operators",
            Status::Ok,
            "no operator token expires within 7 days",
        ),
        Ok(names) => Check::new(
            "access.operators",
            Status::Warn,
            format!(
                "tokens expired or expiring within 7 days: {}",
                names.join(", ")
            ),
        )
        .remedy("rotate them with `diskora operators rotate <id>`"),
        Err(err) => Check::new(
            "access.operators",
            Status::Fail,
            format!("cannot read operators: {err}"),
        ),
    }
}

async fn backup(state: &AdminState) -> Check {
    let Some(config) = &state.backup else {
        return Check::new(
            "backup.age",
            Status::Skip,
            "no [backup] section is configured",
        );
    };
    let limit = f64::from(config.max_age_hours);
    match crate::storage::backup::age_hours(state.store.pool()).await {
        Err(err) => Check::new(
            "backup.age",
            Status::Fail,
            format!("cannot read backups: {err}"),
        ),
        Ok(None) => Check::new("backup.age", Status::Warn, "no backup has been taken yet")
            .remedy("run `diskora backups create`, and schedule it (for example a systemd timer)"),
        Ok(Some(age)) if age > limit => Check::new(
            "backup.age",
            Status::Warn,
            format!("the newest backup is {age:.0} hours old, over the {limit:.0}-hour limit"),
        )
        .remedy("run `diskora backups create`; check the job's error if a scheduled run failed"),
        Ok(Some(age)) => Check::new(
            "backup.age",
            Status::Ok,
            format!("the newest backup is {age:.1} hours old"),
        ),
    }
}

/// A support bundle: the doctor report plus recent jobs, audit entries,
/// storage state and fleet runtime. Contains no tokens or CHAP secrets: the
/// catalog stores only token digests, and session views omit CHAP.
pub async fn bundle(state: &AdminState) -> Value {
    let report = run(state).await;
    let pool = state.store.pool();
    let recent_jobs = match &state.storage {
        Some(s) => s
            .jobs
            .list(50)
            .await
            .map(|j| json!(j))
            .unwrap_or(Value::Null),
        None => Value::Null,
    };
    let audit = crate::storage::catalog::Catalog::new(pool.clone())
        .audit_log(200, None)
        .await
        .map(|a| json!(a))
        .unwrap_or(Value::Null);
    let sessions = match &state.storage {
        Some(s) => s
            .catalog
            .live_sessions()
            .await
            .map(|list| {
                json!(list
                    .iter()
                    .map(|s| json!({
                        "id": s.id, "client_id": s.client_id, "version_id": s.version_id,
                        "state": s.state, "writeback": s.writeback,
                    }))
                    .collect::<Vec<_>>())
            })
            .unwrap_or(Value::Null),
        None => Value::Null,
    };
    let pool_status = match &state.storage {
        Some(s) => s
            .storage
            .pool_status()
            .await
            .map(|p| json!(p))
            .unwrap_or(Value::Null),
        None => Value::Null,
    };
    let clients = state
        .store
        .list()
        .await
        .map(|c| json!(c))
        .unwrap_or(Value::Null);
    let fleet = state
        .fleet
        .fleet()
        .await
        .map(|f| json!(f))
        .unwrap_or(Value::Null);
    let operators = crate::access::OperatorStore::new(pool.clone())
        .list()
        .await
        .map(|o| json!(o))
        .unwrap_or(Value::Null);
    json!({
        "bundle_format": 1,
        "doctor": report,
        "config": state.config_summary.as_ref(),
        "clients": clients,
        "fleet": fleet,
        "sessions": sessions,
        "pool": pool_status,
        "jobs": recent_jobs,
        "audit": audit,
        "operators": operators,
    })
}
