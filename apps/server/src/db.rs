//! SQLite catalog: clients and their assignments. Images, storage sessions,
//! snapshots and jobs live in [`crate::storage::catalog`] on the same pool.

use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous};
use sqlx::{Row, SqlitePool};
use uuid::Uuid;

use crate::mac::MacAddress;

static MIGRATOR: sqlx::migrate::Migrator = sqlx::migrate!("../../migrations");

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ClientState {
    Discovered,
    Enrolled,
}

impl ClientState {
    fn from_db(s: &str) -> Result<Self, StoreError> {
        match s {
            "discovered" => Ok(Self::Discovered),
            "enrolled" => Ok(Self::Enrolled),
            other => Err(StoreError::Corrupt(format!(
                "unknown client state {other:?}"
            ))),
        }
    }
}

/// Boot profiles a client can be assigned.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Profile {
    #[serde(rename = "linux-diagnostic")]
    LinuxDiagnostic,
    /// Boots an operating system from a private iSCSI volume layered on an
    /// image version.
    #[serde(rename = "system-disk")]
    SystemDisk,
}

impl Profile {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::LinuxDiagnostic => "linux-diagnostic",
            Self::SystemDisk => "system-disk",
        }
    }

    fn from_db(s: &str) -> Result<Self, StoreError> {
        s.parse()
            .map_err(|_| StoreError::Corrupt(format!("unknown profile {s:?}")))
    }
}

impl FromStr for Profile {
    type Err = ();
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "linux-diagnostic" => Ok(Self::LinuxDiagnostic),
            "system-disk" => Ok(Self::SystemDisk),
            _ => Err(()),
        }
    }
}

impl std::fmt::Display for Profile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// What happens to a system-disk client's writes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Writeback {
    /// Discarded: every boot starts again from the image version.
    Disposable,
    /// Kept across boots until an operator resets the client.
    Persistent,
    /// An exclusive writable clone that an operator can promote to a new
    /// image version.
    Maintenance,
}

impl Writeback {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Disposable => "disposable",
            Self::Persistent => "persistent",
            Self::Maintenance => "maintenance",
        }
    }

    pub fn from_db(s: &str) -> Result<Self, StoreError> {
        s.parse()
            .map_err(|_| StoreError::Corrupt(format!("unknown writeback {s:?}")))
    }
}

impl FromStr for Writeback {
    type Err = ();
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "disposable" => Ok(Self::Disposable),
            "persistent" => Ok(Self::Persistent),
            "maintenance" => Ok(Self::Maintenance),
            _ => Err(()),
        }
    }
}

impl std::fmt::Display for Writeback {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A boot assignment, as stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Assignment {
    LinuxDiagnostic,
    SystemDisk {
        image_id: Uuid,
        /// An explicit pin; otherwise new sessions use the image's published
        /// version.
        version_id: Option<Uuid>,
        writeback: Writeback,
    },
}

impl Assignment {
    pub const fn profile(&self) -> Profile {
        match self {
            Self::LinuxDiagnostic => Profile::LinuxDiagnostic,
            Self::SystemDisk { .. } => Profile::SystemDisk,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Client {
    pub id: Uuid,
    pub mac: MacAddress,
    pub state: ClientState,
    pub profile: Option<Profile>,
    /// System-disk assignments only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_id: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version_id: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub writeback: Option<Writeback>,
}

impl Client {
    pub fn assignment(&self) -> Option<Assignment> {
        match self.profile? {
            Profile::LinuxDiagnostic => Some(Assignment::LinuxDiagnostic),
            Profile::SystemDisk => Some(Assignment::SystemDisk {
                image_id: self.image_id?,
                version_id: self.version_id,
                writeback: self.writeback?,
            }),
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("client not found")]
    NotFound,
    #[error("client must be enrolled before it can be assigned a profile")]
    NotEnrolled,
    #[error("image not found")]
    ImageNotFound,
    #[error("version {0} is not a version of the assigned image")]
    VersionMismatch(Uuid),
    #[error("catalog contains an invalid record: {0}")]
    Corrupt(String),
    #[error("catalog migration failed: {0}")]
    Migrate(#[from] sqlx::migrate::MigrateError),
    #[error(
        "the catalog was upgraded by a newer Diskora (schema {applied}); this version knows \
         schema {known} at most. Reinstall the newer version, or stop the service and restore \
         the copy taken before that upgrade ({path}.pre-migration-*)"
    )]
    NewerCatalog {
        applied: i64,
        known: i64,
        path: String,
    },
    #[error("catalog error: {0}")]
    Database(#[from] sqlx::Error),
}

const CLIENT_COLUMNS: &str = "id, mac, state, profile, image_id, version_id, writeback";

/// The schema versions this build knows, oldest first.
pub fn known_migrations() -> Vec<i64> {
    MIGRATOR.iter().map(|m| m.version).collect()
}

/// Before any migration runs: refuse a catalog from a newer Diskora, and
/// keep a consistent copy of a catalog that is about to be migrated.
async fn guard_upgrade(pool: &SqlitePool, path: &Path) -> Result<(), StoreError> {
    let has_table: Option<String> = sqlx::query_scalar(
        "SELECT name FROM sqlite_master WHERE type = 'table' AND name = '_sqlx_migrations'",
    )
    .fetch_optional(pool)
    .await?;
    if has_table.is_none() {
        return Ok(());
    }
    let applied: Vec<i64> = sqlx::query_scalar(
        "SELECT version FROM _sqlx_migrations WHERE success = 1 ORDER BY version",
    )
    .fetch_all(pool)
    .await?;
    let known = known_migrations();
    let known_max = known.iter().copied().max().unwrap_or(0);
    if let Some(&newer) = applied.iter().find(|v| !known.contains(v)) {
        return Err(StoreError::NewerCatalog {
            applied: newer.max(applied.iter().copied().max().unwrap_or(newer)),
            known: known_max,
            path: path.display().to_string(),
        });
    }
    let Some(&applied_max) = applied.iter().max() else {
        return Ok(());
    };
    if known.iter().any(|v| !applied.contains(v)) {
        let copy = PathBuf::from(format!("{}.pre-migration-{applied_max}", path.display()));
        let fresh = PathBuf::from(format!("{}.partial", copy.display()));
        let io = |e: std::io::Error| StoreError::Corrupt(format!("pre-migration copy: {e}"));
        match std::fs::remove_file(&fresh) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(io(e)),
            _ => {}
        }
        sqlx::query("VACUUM INTO ?1")
            .bind(fresh.to_string_lossy().into_owned())
            .execute(pool)
            .await?;
        std::fs::OpenOptions::new()
            .write(true)
            .open(&fresh)
            .and_then(|f| f.sync_all())
            .map_err(io)?;
        // A restart loop over a failing migration takes the same copy each
        // time; keep one. A different copy under the same schema (upgraded,
        // rolled back, used, upgraded again) is the newer state: keep it,
        // and the earlier ones as .1 and .2.
        if copy.exists()
            && std::fs::read(&copy).map_err(io)? == std::fs::read(&fresh).map_err(io)?
        {
            std::fs::remove_file(&fresh).map_err(io)?;
            return Ok(());
        }
        rotate_copies(&copy).map_err(io)?;
        std::fs::rename(&fresh, &copy).map_err(io)?;
        tracing::info!(copy = %copy.display(), from = applied_max, to = known_max,
            "catalog copied before upgrading its schema");
    }
    Ok(())
}

/// Earlier pre-migration copies kept per schema, besides the newest.
const COPY_GENERATIONS: u32 = 2;

fn rotate_copies(copy: &Path) -> std::io::Result<()> {
    let generation = |n: u32| {
        if n == 0 {
            copy.to_path_buf()
        } else {
            PathBuf::from(format!("{}.{n}", copy.display()))
        }
    };
    for n in (0..COPY_GENERATIONS).rev() {
        let from = generation(n);
        if from.exists() {
            std::fs::rename(&from, generation(n + 1))?;
        }
    }
    Ok(())
}

#[derive(Clone)]
pub struct ClientStore {
    pool: SqlitePool,
}

impl ClientStore {
    /// Opens (creating if needed) the catalog at `path` and applies migrations.
    pub async fn open(path: &Path) -> Result<Self, StoreError> {
        let options = SqliteConnectOptions::new()
            .filename(path)
            .create_if_missing(true)
            .journal_mode(SqliteJournalMode::Wal)
            .synchronous(SqliteSynchronous::Full)
            .foreign_keys(true)
            .busy_timeout(Duration::from_secs(5));
        let pool = SqlitePoolOptions::new()
            .max_connections(4)
            .connect_with(options)
            .await?;
        guard_upgrade(&pool, path).await?;
        MIGRATOR.run(&pool).await?;
        Ok(Self { pool })
    }

    pub fn pool(&self) -> &SqlitePool {
        &self.pool
    }

    pub async fn close(&self) {
        self.pool.close().await;
    }

    pub async fn ping(&self) -> Result<(), StoreError> {
        sqlx::query("SELECT 1").execute(&self.pool).await?;
        Ok(())
    }

    /// Returns the client for `mac`, recording it as discovered on first
    /// sight. A single upsert statement, so concurrent discoveries of the same
    /// address converge on one row and one ID.
    pub async fn discover(&self, mac: MacAddress) -> Result<Client, StoreError> {
        Ok(self.discover_new(mac).await?.0)
    }

    /// Like [`Self::discover`], also saying whether this call recorded the
    /// client for the first time.
    pub async fn discover_new(&self, mac: MacAddress) -> Result<(Client, bool), StoreError> {
        self.discover_capped(mac, None)
            .await?
            .ok_or_else(|| StoreError::Corrupt("uncapped discovery returned nothing".into()))
    }

    /// Like [`Self::discover_new`], but a new address is recorded only while
    /// fewer than `cap` clients wait in `discovered`. Known clients are
    /// always found. `None`: the cap is reached and nothing was written.
    pub async fn discover_capped(
        &self,
        mac: MacAddress,
        cap: Option<u32>,
    ) -> Result<Option<(Client, bool)>, StoreError> {
        let candidate = Uuid::new_v4();
        // One statement: the count and the insert see the same snapshot.
        // The WHERE clause also keeps SQLite from reading ON CONFLICT as
        // part of the SELECT.
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "INSERT INTO clients (id, mac)              SELECT ?1, ?2 WHERE ?3 IS NULL                OR (SELECT count(*) FROM clients WHERE state = 'discovered') < ?3                OR EXISTS (SELECT 1 FROM clients WHERE mac = ?2)              ON CONFLICT (mac) DO UPDATE                SET last_seen_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')              RETURNING {CLIENT_COLUMNS}"
        )))
        .bind(candidate.to_string())
        .bind(mac.to_string())
        .bind(cap.map(i64::from))
        .fetch_optional(&self.pool)
        .await?;
        let Some(row) = row else { return Ok(None) };
        let client = client_from_row(&row)?;
        let new = client.id == candidate;
        Ok(Some((client, new)))
    }

    pub async fn get(&self, id: Uuid) -> Result<Option<Client>, StoreError> {
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT {CLIENT_COLUMNS} FROM clients WHERE id = ?1"
        )))
        .bind(id.to_string())
        .fetch_optional(&self.pool)
        .await?;
        row.as_ref().map(client_from_row).transpose()
    }

    pub async fn list(&self) -> Result<Vec<Client>, StoreError> {
        let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT {CLIENT_COLUMNS} FROM clients ORDER BY first_seen_at, id"
        )))
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(client_from_row).collect()
    }

    /// Marks a client enrolled. Idempotent: an already-enrolled client keeps
    /// its enrollment time and assignment.
    pub async fn enroll(&self, id: Uuid) -> Result<Client, StoreError> {
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE clients \
               SET state = 'enrolled', \
                   enrolled_at = coalesce(enrolled_at, strftime('%Y-%m-%dT%H:%M:%fZ', 'now')) \
             WHERE id = ?1 \
             RETURNING {CLIENT_COLUMNS}"
        )))
        .bind(id.to_string())
        .fetch_optional(&self.pool)
        .await?;
        match row {
            Some(row) => client_from_row(&row),
            None => Err(StoreError::NotFound),
        }
    }

    /// Assigns `linux-diagnostic`. System-disk assignments carry more and go
    /// through [`Self::set_assignment`].
    pub async fn assign(&self, id: Uuid, profile: Profile) -> Result<Client, StoreError> {
        match profile {
            Profile::LinuxDiagnostic => self.set_assignment(id, Assignment::LinuxDiagnostic).await,
            Profile::SystemDisk => Err(StoreError::Corrupt(
                "a system-disk assignment needs an image and a writeback mode".into(),
            )),
        }
    }

    /// Replaces a client's assignment. A live storage session stays pinned to
    /// the version it was created from; a new assignment applies to the next
    /// session.
    pub async fn set_assignment(
        &self,
        id: Uuid,
        assignment: Assignment,
    ) -> Result<Client, StoreError> {
        let (image, version, writeback) = match assignment {
            Assignment::LinuxDiagnostic => (None, None, None),
            Assignment::SystemDisk {
                image_id,
                version_id,
                writeback,
            } => (
                Some(image_id.to_string()),
                version_id.map(|v| v.to_string()),
                Some(writeback.as_str()),
            ),
        };
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        if let Some(image) = &image {
            let exists = sqlx::query("SELECT 1 FROM images WHERE id = ?1")
                .bind(image)
                .fetch_optional(&mut *tx)
                .await?
                .is_some();
            if !exists {
                return Err(StoreError::ImageNotFound);
            }
            if let (Some(version), Assignment::SystemDisk { version_id, .. }) =
                (&version, assignment)
            {
                let ok = sqlx::query(
                    "SELECT 1 FROM image_versions \
                     WHERE id = ?1 AND image_id = ?2 AND state IN ('validated', 'published')",
                )
                .bind(version)
                .bind(image)
                .fetch_optional(&mut *tx)
                .await?
                .is_some();
                if !ok {
                    return Err(StoreError::VersionMismatch(version_id.unwrap_or_default()));
                }
            }
        }
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE clients SET profile = ?2, image_id = ?3, version_id = ?4, writeback = ?5 \
             WHERE id = ?1 AND state = 'enrolled' \
             RETURNING {CLIENT_COLUMNS}"
        )))
        .bind(id.to_string())
        .bind(assignment.profile().as_str())
        .bind(image)
        .bind(version)
        .bind(writeback)
        .fetch_optional(&mut *tx)
        .await?;
        let result = match row {
            Some(row) => client_from_row(&row),
            None => {
                let exists = sqlx::query("SELECT 1 FROM clients WHERE id = ?1")
                    .bind(id.to_string())
                    .fetch_optional(&mut *tx)
                    .await?
                    .is_some();
                Err(if exists {
                    StoreError::NotEnrolled
                } else {
                    StoreError::NotFound
                })
            }
        };
        tx.commit().await?;
        result
    }

    pub async fn count(&self) -> Result<i64, StoreError> {
        Ok(sqlx::query("SELECT count(*) FROM clients")
            .fetch_one(&self.pool)
            .await?
            .try_get(0)?)
    }
}

fn client_from_row(row: &sqlx::sqlite::SqliteRow) -> Result<Client, StoreError> {
    let id: String = row.try_get("id")?;
    let mac: String = row.try_get("mac")?;
    let state: String = row.try_get("state")?;
    let profile: Option<String> = row.try_get("profile")?;
    let image_id: Option<String> = row.try_get("image_id")?;
    let version_id: Option<String> = row.try_get("version_id")?;
    let writeback: Option<String> = row.try_get("writeback")?;
    Ok(Client {
        id: id
            .parse()
            .map_err(|_| StoreError::Corrupt(format!("invalid client id {id:?}")))?,
        mac: mac
            .parse()
            .map_err(|_| StoreError::Corrupt(format!("invalid mac {mac:?}")))?,
        state: ClientState::from_db(&state)?,
        profile: profile.as_deref().map(Profile::from_db).transpose()?,
        image_id: opt_uuid(image_id)?,
        version_id: opt_uuid(version_id)?,
        writeback: writeback.as_deref().map(Writeback::from_db).transpose()?,
    })
}

pub(crate) fn opt_uuid(s: Option<String>) -> Result<Option<Uuid>, StoreError> {
    s.map(|s| {
        s.parse()
            .map_err(|_| StoreError::Corrupt(format!("invalid id {s:?}")))
    })
    .transpose()
}
