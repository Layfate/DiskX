//! Catalog upgrade bookkeeping (v0.9.0): what schema a catalog holds, which
//! pre-migration copies exist, and rolling back to one of them.
//!
//! [`crate::db::ClientStore::open`] copies a catalog to
//! `<path>.pre-migration-<schema>` before it applies newer migrations, and
//! refuses a catalog from a newer Diskora. Rolling back a package is then:
//! stop the service, run [`rollback`] with the newer build (it knows both
//! schemas), install the older package, start the service.

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::Serialize;
use sqlx::sqlite::SqliteConnectOptions;
use sqlx::{ConnectOptions, Connection, SqliteConnection};

use crate::db::known_migrations;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SchemaState {
    /// No catalog yet; the first start creates one.
    Absent,
    /// Every migration this build knows is applied.
    Current,
    /// Older; the next start copies it, then migrates it.
    NeedsUpgrade,
    /// Written by a newer Diskora; this build refuses to open it.
    Newer,
}

#[derive(Debug, Clone, Serialize)]
pub struct CopyInfo {
    pub path: PathBuf,
    /// The newest migration applied in the copy.
    pub schema: i64,
    /// 0 for the newest copy at this schema; 1 and 2 for earlier ones.
    pub generation: u32,
}

#[derive(Debug, Clone, Serialize)]
pub struct CatalogStatus {
    pub path: PathBuf,
    pub state: SchemaState,
    pub applied: Vec<i64>,
    pub known: Vec<i64>,
    /// Oldest first.
    pub copies: Vec<CopyInfo>,
}

#[derive(Debug, Clone, Serialize)]
pub struct RollbackReport {
    pub installed_from: PathBuf,
    pub schema: i64,
    /// Where the catalog that was in place went, if there was one.
    pub set_aside: Option<PathBuf>,
}

#[derive(Debug, thiserror::Error)]
pub enum UpgradeError {
    #[error("no pre-migration copy next to {0}; nothing to roll back to")]
    NoCopy(PathBuf),
    #[error("{path} is not a usable catalog copy: {reason}")]
    BadCopy { path: PathBuf, reason: String },
    #[error("{0}")]
    Io(#[from] std::io::Error),
    #[error("catalog error: {0}")]
    Database(#[from] sqlx::Error),
}

async fn connect(path: &Path) -> Result<SqliteConnection, sqlx::Error> {
    SqliteConnectOptions::new()
        .filename(path)
        .create_if_missing(false)
        .busy_timeout(Duration::from_secs(5))
        .connect()
        .await
}

/// Successful migrations recorded in the catalog, oldest first.
async fn applied_migrations(conn: &mut SqliteConnection) -> Result<Vec<i64>, sqlx::Error> {
    let has_table: Option<String> = sqlx::query_scalar(
        "SELECT name FROM sqlite_master WHERE type = 'table' AND name = '_sqlx_migrations'",
    )
    .fetch_optional(&mut *conn)
    .await?;
    if has_table.is_none() {
        return Ok(Vec::new());
    }
    sqlx::query_scalar("SELECT version FROM _sqlx_migrations WHERE success = 1 ORDER BY version")
        .fetch_all(&mut *conn)
        .await
}

fn classify(applied: &[i64], known: &[i64]) -> SchemaState {
    if applied.iter().any(|v| !known.contains(v)) {
        SchemaState::Newer
    } else if known.iter().all(|v| applied.contains(v)) {
        SchemaState::Current
    } else {
        SchemaState::NeedsUpgrade
    }
}

/// Pre-migration copies next to `path`, oldest first; the last is the
/// catalog as it was just before the most recent upgrade.
pub fn copies(path: &Path) -> Result<Vec<CopyInfo>, std::io::Error> {
    let Some(name) = path.file_name().map(|n| n.to_string_lossy().into_owned()) else {
        return Ok(Vec::new());
    };
    let dir = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
        _ => PathBuf::from("."),
    };
    let prefix = format!("{name}.pre-migration-");
    let mut found = Vec::new();
    let entries = match std::fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(found),
        Err(err) => return Err(err),
    };
    for entry in entries {
        let entry = entry?;
        let file = entry.file_name().to_string_lossy().into_owned();
        let Some(rest) = file.strip_prefix(&prefix) else {
            continue;
        };
        let (schema, generation) = match rest.split_once('.') {
            Some((s, g)) => (s.parse::<i64>().ok(), g.parse::<u32>().ok()),
            None => (rest.parse::<i64>().ok(), Some(0)),
        };
        if let (Some(schema), Some(generation)) = (schema, generation) {
            found.push(CopyInfo {
                path: entry.path(),
                schema,
                generation,
            });
        }
    }
    // Oldest first: lower schemas, and earlier generations of one schema.
    found.sort_by_key(|c| (c.schema, std::cmp::Reverse(c.generation)));
    Ok(found)
}

/// Reports the catalog's schema against this build, without migrating it.
pub async fn status(path: &Path) -> Result<CatalogStatus, UpgradeError> {
    let known = known_migrations();
    let copies = copies(path)?;
    if !path.exists() {
        return Ok(CatalogStatus {
            path: path.to_path_buf(),
            state: SchemaState::Absent,
            applied: Vec::new(),
            known,
            copies,
        });
    }
    let mut conn = connect(path).await?;
    let applied = applied_migrations(&mut conn).await?;
    conn.close().await?;
    Ok(CatalogStatus {
        path: path.to_path_buf(),
        state: classify(&applied, &known),
        applied,
        known,
        copies,
    })
}

/// Puts a pre-migration copy back in place of the catalog. The service must
/// be stopped. `to` picks a copy; by default the newest one, which is the
/// catalog as it was just before the most recent upgrade. The catalog in
/// place is moved aside (with any write-ahead log), never deleted, and the
/// copy itself is kept.
pub async fn rollback(path: &Path, to: Option<&Path>) -> Result<RollbackReport, UpgradeError> {
    let copy = match to {
        Some(p) => p.to_path_buf(),
        None => copies(path)?
            .pop()
            .map(|c| c.path)
            .ok_or_else(|| UpgradeError::NoCopy(path.to_path_buf()))?,
    };
    let bad = |reason: String| UpgradeError::BadCopy {
        path: copy.clone(),
        reason,
    };

    // The copy must be a whole, consistent catalog that this build could
    // also have written.
    let mut conn = connect(&copy).await.map_err(|e| bad(e.to_string()))?;
    let check: String = sqlx::query_scalar("PRAGMA integrity_check")
        .fetch_one(&mut conn)
        .await
        .map_err(|e| bad(e.to_string()))?;
    if check != "ok" {
        return Err(bad(format!("integrity check: {check}")));
    }
    let applied = applied_migrations(&mut conn)
        .await
        .map_err(|e| bad(e.to_string()))?;
    let stamp: String = sqlx::query_scalar("SELECT strftime('%Y%m%dT%H%M%SZ', 'now')")
        .fetch_one(&mut conn)
        .await?;
    conn.close().await?;
    let Some(&schema) = applied.last() else {
        return Err(bad("it records no migrations".into()));
    };
    if classify(&applied, &known_migrations()) == SchemaState::Newer {
        return Err(bad(format!(
            "it holds schema {schema}, newer than this build knows"
        )));
    }

    let set_aside = if path.exists() {
        let aside = PathBuf::from(format!("{}.rolled-back-{stamp}", path.display()));
        for suffix in ["-wal", "-shm"] {
            let side = PathBuf::from(format!("{}{suffix}", path.display()));
            if side.exists() {
                std::fs::rename(&side, format!("{}{suffix}", aside.display()))?;
            }
        }
        std::fs::rename(path, &aside)?;
        Some(aside)
    } else {
        None
    };
    // Copy to a temporary name first, so a half-written file is never at
    // `path`.
    let partial = PathBuf::from(format!("{}.rollback-partial", path.display()));
    std::fs::copy(&copy, &partial)?;
    std::fs::OpenOptions::new()
        .write(true)
        .open(&partial)?
        .sync_all()?;
    std::fs::rename(&partial, path)?;
    tracing::info!(copy = %copy.display(), schema, "catalog rolled back to a pre-migration copy");
    Ok(RollbackReport {
        installed_from: copy,
        schema,
        set_aside,
    })
}
