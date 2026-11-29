//! Backup sets and offline restore.
//!
//! A backup set is a group of files in one directory, all named
//! `diskora-<UTC stamp>-<id>.*`:
//!
//! - `.catalog.db`: a consistent copy of the catalog (`VACUUM INTO`).
//! - `.<version id>.raw`: every validated or published image version,
//!   exported by the helper and checked against its recorded BLAKE3.
//! - `.manifest.json`: what is in the set, with digests, written last.
//!
//! [`restore_offline`] rebuilds a server from a set: it verifies every file,
//! installs the catalog on a server that has none, settles everything whose
//! storage is not in the set, and queues a `backup.restore` job that
//! re-imports the image versions when the server starts.

use std::io::Read;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use super::catalog::NOW;
use super::jobs::{JobSpec, Jobs};
use crate::db::{ClientStore, StoreError};

pub const MANIFEST_FORMAT: u32 = 1;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    pub format: u32,
    pub diskora_version: String,
    pub backup_id: Uuid,
    pub created_at: String,
    pub prefix: String,
    /// File names, relative to the manifest's directory.
    pub catalog_file: String,
    pub catalog_sha256: String,
    pub versions: Vec<ManifestVersion>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManifestVersion {
    pub id: Uuid,
    pub image_id: Uuid,
    pub image_name: String,
    pub number: i64,
    pub state: String,
    pub size: u64,
    pub blake3: String,
    pub file: String,
}

#[derive(Debug, thiserror::Error)]
pub enum RestoreError {
    #[error("cannot read {path}: {source}")]
    Read {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("{0} is not a Diskora backup manifest: {1}")]
    Manifest(PathBuf, String),
    #[error("manifest format {0} is newer than this Diskora understands ({MANIFEST_FORMAT})")]
    Format(u32),
    #[error("{file}: expected {what} {expected}, found {found}")]
    Mismatch {
        file: String,
        what: &'static str,
        expected: String,
        found: String,
    },
    #[error(
        "{0} already exists; restore only into a server without a catalog \
         (stop diskora-server and move the old catalog away first)"
    )]
    CatalogExists(PathBuf),
    #[error("cannot write {path}: {source}")]
    Write {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error(transparent)]
    Store(#[from] StoreError),
}

impl Manifest {
    pub fn load(path: &Path) -> Result<Self, RestoreError> {
        let text = std::fs::read_to_string(path).map_err(|source| RestoreError::Read {
            path: path.to_path_buf(),
            source,
        })?;
        let manifest: Self = serde_json::from_str(&text)
            .map_err(|e| RestoreError::Manifest(path.to_path_buf(), e.to_string()))?;
        if manifest.format > MANIFEST_FORMAT {
            return Err(RestoreError::Format(manifest.format));
        }
        // File names must stay inside the set's directory.
        for name in
            std::iter::once(&manifest.catalog_file).chain(manifest.versions.iter().map(|v| &v.file))
        {
            if name.is_empty() || name.contains(['/', '\\']) || name.starts_with('.') {
                return Err(RestoreError::Manifest(
                    path.to_path_buf(),
                    format!("file name {name:?} is not a plain name"),
                ));
            }
        }
        Ok(manifest)
    }
}

fn read_err(path: &Path) -> impl FnOnce(std::io::Error) -> RestoreError + '_ {
    move |source| RestoreError::Read {
        path: path.to_path_buf(),
        source,
    }
}

pub fn sha256_file(path: &Path) -> Result<String, RestoreError> {
    let mut file = std::fs::File::open(path).map_err(read_err(path))?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let n = file.read(&mut buf).map_err(read_err(path))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect())
}

/// BLAKE3 and length of a file.
pub fn blake3_file(path: &Path) -> Result<(String, u64), RestoreError> {
    let mut file = std::fs::File::open(path).map_err(read_err(path))?;
    let mut hasher = blake3::Hasher::new();
    let mut buf = vec![0u8; 1 << 20];
    let mut len = 0u64;
    loop {
        let n = file.read(&mut buf).map_err(read_err(path))?;
        if n == 0 {
            break;
        }
        len += n as u64;
        hasher.update(&buf[..n]);
    }
    Ok((hasher.finalize().to_hex().to_string(), len))
}

/// Writes `bytes` to `path` through a temporary file and a rename, synced.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), RestoreError> {
    use std::io::Write;
    let tmp = path.with_extension("tmp");
    let write = || -> std::io::Result<()> {
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        std::fs::rename(&tmp, path)
    };
    write().map_err(|source| RestoreError::Write {
        path: path.to_path_buf(),
        source,
    })
}

/// What [`restore_offline`] did.
#[derive(Debug, Clone, Serialize)]
pub struct RestoreReport {
    pub backup_id: Uuid,
    pub created_at: String,
    pub versions_verified: usize,
    pub sessions_settled: u64,
    pub game_disks_settled: u64,
    pub snapshots_settled: u64,
    pub drafts_retired: u64,
    pub restore_job: Uuid,
}

/// Restores a backup set onto a server that has no catalog yet. Verifies
/// the catalog's SHA-256 and every image file's length and BLAKE3 before
/// writing anything. The server must not be running.
pub async fn restore_offline(
    manifest_path: &Path,
    catalog_path: &Path,
) -> Result<RestoreReport, RestoreError> {
    let manifest = Manifest::load(manifest_path)?;
    let dir = manifest_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));

    // 1. Verify everything first.
    let catalog_file = dir.join(&manifest.catalog_file);
    let found = sha256_file(&catalog_file)?;
    if found != manifest.catalog_sha256 {
        return Err(RestoreError::Mismatch {
            file: manifest.catalog_file.clone(),
            what: "SHA-256",
            expected: manifest.catalog_sha256.clone(),
            found,
        });
    }
    for v in &manifest.versions {
        let (digest, len) = blake3_file(&dir.join(&v.file))?;
        if len != v.size {
            return Err(RestoreError::Mismatch {
                file: v.file.clone(),
                what: "length",
                expected: v.size.to_string(),
                found: len.to_string(),
            });
        }
        if digest != v.blake3 {
            return Err(RestoreError::Mismatch {
                file: v.file.clone(),
                what: "BLAKE3",
                expected: v.blake3.clone(),
                found: digest,
            });
        }
    }

    // 2. Only into an empty server.
    for suffix in ["", "-wal", "-shm"] {
        let p = PathBuf::from(format!("{}{suffix}", catalog_path.display()));
        if p.exists() {
            return Err(RestoreError::CatalogExists(p));
        }
    }
    std::fs::copy(&catalog_file, catalog_path).map_err(|source| RestoreError::Write {
        path: catalog_path.to_path_buf(),
        source,
    })?;
    std::fs::OpenOptions::new()
        .write(true)
        .open(catalog_path)
        .and_then(|f| f.sync_all())
        .map_err(|source| RestoreError::Write {
            path: catalog_path.to_path_buf(),
            source,
        })?;

    // 3. Migrate forward and settle what the set does not hold.
    let store = ClientStore::open(catalog_path).await?;
    let pool = store.pool();
    let why = format!(
        "restored from backup {}; storage not in the backup",
        manifest.prefix
    );
    let sessions = sqlx::query(sqlx::AssertSqlSafe(format!(
        "UPDATE storage_sessions SET state = 'removed', removed_at = {NOW}, detail = ?1 \
         WHERE state <> 'removed'"
    )))
    .bind(&why)
    .execute(pool)
    .await
    .map_err(StoreError::from)?
    .rows_affected();
    let game_disks = sqlx::query(sqlx::AssertSqlSafe(format!(
        "UPDATE game_disks SET state = 'removed', removed_at = {NOW}, detail = ?1 \
         WHERE state <> 'removed'"
    )))
    .bind(&why)
    .execute(pool)
    .await
    .map_err(StoreError::from)?
    .rows_affected();
    let snapshots = sqlx::query(sqlx::AssertSqlSafe(format!(
        "UPDATE snapshots SET state = 'deleted', deleted_at = {NOW} WHERE state <> 'deleted'"
    )))
    .execute(pool)
    .await
    .map_err(StoreError::from)?
    .rows_affected();
    let drafts = sqlx::query(sqlx::AssertSqlSafe(format!(
        "UPDATE image_versions SET state = 'retired', retired_at = {NOW}, \
           retired_reason = 'draft at backup time; not restored' WHERE state = 'draft'"
    )))
    .execute(pool)
    .await
    .map_err(StoreError::from)?
    .rows_affected();

    let correlation = Uuid::new_v4().to_string();
    let submitted = Jobs::new(pool.clone())
        .submit(JobSpec {
            kind: super::ops::BACKUP_RESTORE,
            resource: super::ops::BACKUP_RESOURCE.to_owned(),
            payload: serde_json::json!({ "manifest": manifest_path }),
            actor: "restore",
            correlation_id: &correlation,
            idempotency_key: None,
            not_before: None,
        })
        .await
        .map_err(|e| match e {
            super::jobs::SubmitError::Store(s) => RestoreError::Store(s),
            super::jobs::SubmitError::Conflict(k) => {
                RestoreError::Store(StoreError::Corrupt(format!("unexpected key {k}")))
            }
        })?;
    let job = match submitted {
        super::jobs::Submitted::Created(j) | super::jobs::Submitted::Replayed(j) => j,
    };
    let _ = super::catalog::Catalog::new(pool.clone())
        .audit(
            "restore",
            "backup.restore",
            &format!("backup:{}", manifest.backup_id),
            "requested",
            &correlation,
            Some(job.id),
            Some(&format!(
                "{} versions verified; {sessions} sessions, {game_disks} game disks, \
                 {snapshots} snapshots settled",
                manifest.versions.len()
            )),
        )
        .await;
    store.close().await;
    Ok(RestoreReport {
        backup_id: manifest.backup_id,
        created_at: manifest.created_at,
        versions_verified: manifest.versions.len(),
        sessions_settled: sessions,
        game_disks_settled: game_disks,
        snapshots_settled: snapshots,
        drafts_retired: drafts,
        restore_job: job.id,
    })
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BackupRecord {
    pub id: Uuid,
    pub job_id: Option<Uuid>,
    pub dir: String,
    pub prefix: String,
    pub created_at: String,
    pub catalog_sha256: String,
    pub versions: i64,
    pub bytes: i64,
}

pub async fn list(pool: &sqlx::SqlitePool) -> Result<Vec<BackupRecord>, StoreError> {
    use sqlx::Row;
    let rows = sqlx::query(
        "SELECT id, job_id, dir, prefix, created_at, catalog_sha256, versions, bytes \
         FROM backups ORDER BY created_at DESC LIMIT 100",
    )
    .fetch_all(pool)
    .await?;
    rows.iter()
        .map(|r| {
            let id: String = r.try_get("id")?;
            let job: Option<String> = r.try_get("job_id")?;
            Ok(BackupRecord {
                id: id
                    .parse()
                    .map_err(|_| StoreError::Corrupt(format!("backup id {id}")))?,
                job_id: job.and_then(|j| j.parse().ok()),
                dir: r.try_get("dir")?,
                prefix: r.try_get("prefix")?,
                created_at: r.try_get("created_at")?,
                catalog_sha256: r.try_get("catalog_sha256")?,
                versions: r.try_get("versions")?,
                bytes: r.try_get("bytes")?,
            })
        })
        .collect()
}

/// Hours since the newest backup, if there is one.
pub async fn age_hours(pool: &sqlx::SqlitePool) -> Result<Option<f64>, StoreError> {
    let age: Option<f64> = sqlx::query_scalar(
        "SELECT (julianday('now') - julianday(max(created_at))) * 24 FROM backups",
    )
    .fetch_one(pool)
    .await?;
    Ok(age)
}
