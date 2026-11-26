//! SQLite catalog for client metadata.

use std::path::Path;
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

/// Boot profiles a client can be assigned. v0.1.0 has exactly one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Profile {
    #[serde(rename = "linux-diagnostic")]
    LinuxDiagnostic,
}

impl Profile {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::LinuxDiagnostic => "linux-diagnostic",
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
            _ => Err(()),
        }
    }
}

impl std::fmt::Display for Profile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Client {
    pub id: Uuid,
    pub mac: MacAddress,
    pub state: ClientState,
    pub profile: Option<Profile>,
}

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("client not found")]
    NotFound,
    #[error("client must be enrolled before it can be assigned a profile")]
    NotEnrolled,
    #[error("catalog contains an invalid record: {0}")]
    Corrupt(String),
    #[error("catalog migration failed: {0}")]
    Migrate(#[from] sqlx::migrate::MigrateError),
    #[error("catalog error: {0}")]
    Database(#[from] sqlx::Error),
}

const CLIENT_COLUMNS: &str = "id, mac, state, profile";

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
        MIGRATOR.run(&pool).await?;
        Ok(Self { pool })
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
        let row = sqlx::query(&format!(
            "INSERT INTO clients (id, mac) VALUES (?1, ?2) \
             ON CONFLICT (mac) DO UPDATE \
               SET last_seen_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now') \
             RETURNING {CLIENT_COLUMNS}"
        ))
        .bind(Uuid::new_v4().to_string())
        .bind(mac.to_string())
        .fetch_one(&self.pool)
        .await?;
        client_from_row(&row)
    }

    pub async fn get(&self, id: Uuid) -> Result<Option<Client>, StoreError> {
        let row = sqlx::query(&format!(
            "SELECT {CLIENT_COLUMNS} FROM clients WHERE id = ?1"
        ))
        .bind(id.to_string())
        .fetch_optional(&self.pool)
        .await?;
        row.as_ref().map(client_from_row).transpose()
    }

    pub async fn list(&self) -> Result<Vec<Client>, StoreError> {
        let rows = sqlx::query(&format!(
            "SELECT {CLIENT_COLUMNS} FROM clients ORDER BY first_seen_at, id"
        ))
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(client_from_row).collect()
    }

    /// Marks a client enrolled. Idempotent: an already-enrolled client keeps
    /// its enrollment time and assignment.
    pub async fn enroll(&self, id: Uuid) -> Result<Client, StoreError> {
        let row = sqlx::query(&format!(
            "UPDATE clients \
               SET state = 'enrolled', \
                   enrolled_at = coalesce(enrolled_at, strftime('%Y-%m-%dT%H:%M:%fZ', 'now')) \
             WHERE id = ?1 \
             RETURNING {CLIENT_COLUMNS}"
        ))
        .bind(id.to_string())
        .fetch_optional(&self.pool)
        .await?;
        match row {
            Some(row) => client_from_row(&row),
            None => Err(StoreError::NotFound),
        }
    }

    pub async fn assign(&self, id: Uuid, profile: Profile) -> Result<Client, StoreError> {
        let mut tx = self.pool.begin().await?;
        let row = sqlx::query(&format!(
            "UPDATE clients SET profile = ?2 \
             WHERE id = ?1 AND state = 'enrolled' \
             RETURNING {CLIENT_COLUMNS}"
        ))
        .bind(id.to_string())
        .bind(profile.as_str())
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
    Ok(Client {
        id: id
            .parse()
            .map_err(|_| StoreError::Corrupt(format!("invalid client id {id:?}")))?,
        mac: mac
            .parse()
            .map_err(|_| StoreError::Corrupt(format!("invalid mac {mac:?}")))?,
        state: ClientState::from_db(&state)?,
        profile: profile.as_deref().map(Profile::from_db).transpose()?,
    })
}
