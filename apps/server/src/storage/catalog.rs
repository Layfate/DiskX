//! Catalog records for images, versions, storage sessions, snapshots and the
//! audit log.
//!
//! Checks that guard a write are folded into the write statement itself
//! (`UPDATE ... WHERE NOT EXISTS ...`), so concurrent requests cannot both
//! pass a check and then both write.

use serde::{Deserialize, Serialize};
use sqlx::sqlite::SqliteRow;
use sqlx::{Row, SqlitePool};
use uuid::Uuid;

use diskora_storage::{VolumeName, VolumeRef};

use crate::db::{opt_uuid, StoreError, Writeback};

pub const NOW: &str = "strftime('%Y-%m-%dT%H:%M:%fZ', 'now')";

pub(super) fn uuid_col(row: &SqliteRow, col: &str) -> Result<Uuid, StoreError> {
    let s: String = row.try_get(col)?;
    s.parse()
        .map_err(|_| StoreError::Corrupt(format!("invalid {col} {s:?}")))
}

pub(super) fn opt_uuid_col(row: &SqliteRow, col: &str) -> Result<Option<Uuid>, StoreError> {
    opt_uuid(row.try_get(col)?)
}

fn opt_u64_col(row: &SqliteRow, col: &str) -> Result<Option<u64>, StoreError> {
    let v: Option<i64> = row.try_get(col)?;
    v.map(|v| u64::try_from(v).map_err(|_| StoreError::Corrupt(format!("negative {col}"))))
        .transpose()
}

macro_rules! text_enum {
    ($(#[$meta:meta])* $name:ident { $($variant:ident => $text:literal),+ $(,)? }) => {
        $(#[$meta])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
        pub enum $name {
            $(#[serde(rename = $text)] $variant),+
        }

        impl $name {
            pub const fn as_str(self) -> &'static str {
                match self { $(Self::$variant => $text),+ }
            }

            pub fn from_db(s: &str) -> Result<Self, StoreError> {
                match s {
                    $($text => Ok(Self::$variant),)+
                    other => Err(StoreError::Corrupt(format!(
                        concat!("unknown ", stringify!($name), " {:?}"), other
                    ))),
                }
            }
        }

        impl std::fmt::Display for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str(self.as_str())
            }
        }
    };
}

text_enum!(VersionState {
    Draft => "draft",
    Validated => "validated",
    Published => "published",
    Retired => "retired",
});

text_enum!(SessionState {
    Provisioning => "provisioning",
    Ready => "ready",
    Resetting => "resetting",
    Unknown => "unknown",
    Removed => "removed",
});

text_enum!(SnapshotState {
    Creating => "creating",
    Ready => "ready",
    Deleting => "deleting",
    Deleted => "deleted",
    Unknown => "unknown",
});

text_enum!(
    /// What an image's versions are: operating-system disks that boot, or
    /// shared game bases exported next to a system disk.
    ImageKind {
        System => "system",
        Game => "game",
    }
);

text_enum!(
    /// How a version's bytes arrived.
    SourceKind {
        Raw => "raw",
        Vhd => "vhd",
        Vhdx => "vhdx",
        Wim => "wim",
        Maintenance => "maintenance",
    }
);

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Image {
    pub id: Uuid,
    pub name: String,
    pub kind: ImageKind,
    pub published_version_id: Option<Uuid>,
    pub created_at: String,
}

const IMAGE_COLUMNS: &str = "id, name, kind, published_version_id, created_at";

fn image_from_row(row: &SqliteRow) -> Result<Image, StoreError> {
    let kind: String = row.try_get("kind")?;
    Ok(Image {
        id: uuid_col(row, "id")?,
        name: row.try_get("name")?,
        kind: ImageKind::from_db(&kind)?,
        published_version_id: opt_uuid_col(row, "published_version_id")?,
        created_at: row.try_get("created_at")?,
    })
}

/// One move of an image's published pointer.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Publication {
    pub seq: i64,
    pub version_id: Uuid,
    pub previous_id: Option<Uuid>,
    pub action: String,
    pub actor: String,
    pub job_id: Option<Uuid>,
    pub at: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Version {
    pub id: Uuid,
    pub image_id: Uuid,
    pub number: i64,
    pub state: VersionState,
    pub source_format: SourceKind,
    pub architecture: String,
    pub os_build: Option<String>,
    pub driver_profile: Option<String>,
    pub virtual_size: Option<u64>,
    pub partition_layout: Option<String>,
    pub boot_files: Option<String>,
    pub blake3: Option<String>,
    pub parent_version_id: Option<Uuid>,
    pub volume_name: String,
    pub volume_uuid: Option<String>,
    pub note: Option<String>,
    pub created_at: String,
    pub validated_at: Option<String>,
    pub published_at: Option<String>,
    pub retired_at: Option<String>,
    pub retired_reason: Option<String>,
}

impl Version {
    pub fn volume(&self) -> Result<VolumeName, StoreError> {
        VolumeName::parse(&self.volume_name)
            .map_err(|e| StoreError::Corrupt(format!("version {}: {e}", self.id)))
    }

    /// The backend reference, once the volume's UUID is recorded.
    pub fn volume_ref(&self) -> Result<Option<VolumeRef>, StoreError> {
        let name = self.volume()?;
        Ok(self
            .volume_uuid
            .clone()
            .map(|uuid| VolumeRef { name, uuid }))
    }

    pub fn bootable(&self) -> bool {
        matches!(
            self.state,
            VersionState::Validated | VersionState::Published
        )
    }
}

const VERSION_COLUMNS: &str = "id, image_id, number, state, source_format, architecture, \
    os_build, driver_profile, virtual_size, partition_layout, boot_files, blake3, \
    parent_version_id, volume_name, volume_uuid, note, created_at, validated_at, \
    published_at, retired_at, retired_reason";

fn version_from_row(row: &SqliteRow) -> Result<Version, StoreError> {
    let state: String = row.try_get("state")?;
    let source: String = row.try_get("source_format")?;
    Ok(Version {
        id: uuid_col(row, "id")?,
        image_id: uuid_col(row, "image_id")?,
        number: row.try_get("number")?,
        state: VersionState::from_db(&state)?,
        source_format: SourceKind::from_db(&source)?,
        architecture: row.try_get("architecture")?,
        os_build: row.try_get("os_build")?,
        driver_profile: row.try_get("driver_profile")?,
        virtual_size: opt_u64_col(row, "virtual_size")?,
        partition_layout: row.try_get("partition_layout")?,
        boot_files: row.try_get("boot_files")?,
        blake3: row.try_get("blake3")?,
        parent_version_id: opt_uuid_col(row, "parent_version_id")?,
        volume_name: row.try_get("volume_name")?,
        volume_uuid: row.try_get("volume_uuid")?,
        note: row.try_get("note")?,
        created_at: row.try_get("created_at")?,
        validated_at: row.try_get("validated_at")?,
        published_at: row.try_get("published_at")?,
        retired_at: row.try_get("retired_at")?,
        retired_reason: row.try_get("retired_reason")?,
    })
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Session {
    pub id: Uuid,
    pub client_id: Uuid,
    pub version_id: Uuid,
    pub writeback: Writeback,
    pub state: SessionState,
    pub volume_name: String,
    pub volume_uuid: Option<String>,
    pub target_name: String,
    pub target_iqn: Option<String>,
    pub initiator_iqn: String,
    pub chap_user: String,
    /// Never serialized: API responses, events and logs omit it.
    #[serde(skip)]
    pub chap_secret: String,
    pub restored_from: Option<Uuid>,
    pub boot_count: i64,
    pub detail: Option<String>,
    pub created_at: String,
    pub updated_at: String,
    pub last_boot_at: Option<String>,
    pub removed_at: Option<String>,
}

impl Session {
    pub fn volume(&self) -> Result<VolumeName, StoreError> {
        VolumeName::parse(&self.volume_name)
            .map_err(|e| StoreError::Corrupt(format!("session {}: {e}", self.id)))
    }

    pub fn volume_ref(&self) -> Result<Option<VolumeRef>, StoreError> {
        let name = self.volume()?;
        Ok(self
            .volume_uuid
            .clone()
            .map(|uuid| VolumeRef { name, uuid }))
    }

    pub fn target(&self) -> Result<diskora_storage::TargetName, StoreError> {
        diskora_storage::TargetName::parse(&self.target_name)
            .map_err(|e| StoreError::Corrupt(format!("session {}: {e}", self.id)))
    }
}

const SESSION_COLUMNS: &str = "id, client_id, version_id, writeback, state, volume_name, \
    volume_uuid, target_name, target_iqn, initiator_iqn, chap_user, chap_secret, \
    restored_from, boot_count, detail, created_at, updated_at, last_boot_at, removed_at";

fn session_from_row(row: &SqliteRow) -> Result<Session, StoreError> {
    let state: String = row.try_get("state")?;
    let writeback: String = row.try_get("writeback")?;
    Ok(Session {
        id: uuid_col(row, "id")?,
        client_id: uuid_col(row, "client_id")?,
        version_id: uuid_col(row, "version_id")?,
        writeback: Writeback::from_db(&writeback)?,
        state: SessionState::from_db(&state)?,
        volume_name: row.try_get("volume_name")?,
        volume_uuid: row.try_get("volume_uuid")?,
        target_name: row.try_get("target_name")?,
        target_iqn: row.try_get("target_iqn")?,
        initiator_iqn: row.try_get("initiator_iqn")?,
        chap_user: row.try_get("chap_user")?,
        chap_secret: row.try_get("chap_secret")?,
        restored_from: opt_uuid_col(row, "restored_from")?,
        boot_count: row.try_get("boot_count")?,
        detail: row.try_get("detail")?,
        created_at: row.try_get("created_at")?,
        updated_at: row.try_get("updated_at")?,
        last_boot_at: row.try_get("last_boot_at")?,
        removed_at: row.try_get("removed_at")?,
    })
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Snapshot {
    pub id: Uuid,
    pub client_id: Uuid,
    pub session_id: Uuid,
    pub version_id: Uuid,
    pub state: SnapshotState,
    pub consistency: String,
    pub volume_name: String,
    pub volume_uuid: Option<String>,
    pub label: Option<String>,
    pub keep: bool,
    pub created_at: String,
    pub deleted_at: Option<String>,
}

impl Snapshot {
    pub fn volume(&self) -> Result<VolumeName, StoreError> {
        VolumeName::parse(&self.volume_name)
            .map_err(|e| StoreError::Corrupt(format!("snapshot {}: {e}", self.id)))
    }

    pub fn volume_ref(&self) -> Result<Option<VolumeRef>, StoreError> {
        let name = self.volume()?;
        Ok(self
            .volume_uuid
            .clone()
            .map(|uuid| VolumeRef { name, uuid }))
    }
}

const SNAPSHOT_COLUMNS: &str = "id, client_id, session_id, version_id, state, consistency, \
    volume_name, volume_uuid, label, keep, created_at, deleted_at";

fn snapshot_from_row(row: &SqliteRow) -> Result<Snapshot, StoreError> {
    let state: String = row.try_get("state")?;
    let keep: i64 = row.try_get("keep")?;
    Ok(Snapshot {
        id: uuid_col(row, "id")?,
        client_id: uuid_col(row, "client_id")?,
        session_id: uuid_col(row, "session_id")?,
        version_id: uuid_col(row, "version_id")?,
        state: SnapshotState::from_db(&state)?,
        consistency: row.try_get("consistency")?,
        volume_name: row.try_get("volume_name")?,
        volume_uuid: row.try_get("volume_uuid")?,
        label: row.try_get("label")?,
        keep: keep != 0,
        created_at: row.try_get("created_at")?,
        deleted_at: row.try_get("deleted_at")?,
    })
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AuditEntry {
    pub seq: i64,
    pub at: String,
    pub actor: String,
    pub action: String,
    pub resource: String,
    pub outcome: String,
    pub correlation_id: String,
    pub job_id: Option<Uuid>,
    pub detail: Option<String>,
}

/// Why a version cannot be retired.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize)]
pub struct VersionReferences {
    pub published_pointer: bool,
    pub live_sessions: i64,
    pub snapshots: i64,
    pub pinned_clients: i64,
    pub live_game_disks: i64,
    pub pinned_game_assignments: i64,
}

impl VersionReferences {
    pub fn any(&self) -> bool {
        self.published_pointer
            || self.live_sessions > 0
            || self.snapshots > 0
            || self.pinned_clients > 0
            || self.live_game_disks > 0
            || self.pinned_game_assignments > 0
    }

    /// Why a version is still in use, for error messages.
    pub fn describe(&self, number: i64) -> String {
        format!(
            "version {number} is still referenced: published pointer {}, {} live session(s), \
             {} snapshot(s), {} pinned client(s), {} live game disk(s), {} pinned game \
             assignment(s)",
            self.published_pointer,
            self.live_sessions,
            self.snapshots,
            self.pinned_clients,
            self.live_game_disks,
            self.pinned_game_assignments
        )
    }
}

/// New session identity, chosen before any backend call.
pub struct NewSession<'a> {
    pub id: Uuid,
    pub client_id: Uuid,
    pub version_id: Uuid,
    pub writeback: Writeback,
    pub initiator_iqn: &'a str,
    pub chap_user: &'a str,
    pub chap_secret: &'a str,
    pub restored_from: Option<Uuid>,
}

pub fn version_volume_name(id: Uuid) -> String {
    format!("dsk-v-{}", id.simple())
}

pub fn session_volume_name(id: Uuid) -> String {
    format!("dsk-c-{}", id.simple())
}

pub fn snapshot_volume_name(id: Uuid) -> String {
    format!("dsk-p-{}", id.simple())
}

pub fn game_disk_volume_name(id: Uuid) -> String {
    format!("dsk-g-{}", id.simple())
}

/// Catalog queries over the shared pool.
#[derive(Clone)]
pub struct Catalog {
    pool: SqlitePool,
}

fn is_unique_violation(err: &sqlx::Error) -> bool {
    matches!(err, sqlx::Error::Database(db) if db.is_unique_violation())
}

impl Catalog {
    pub fn new(pool: SqlitePool) -> Self {
        Self { pool }
    }

    pub fn pool(&self) -> &SqlitePool {
        &self.pool
    }

    // ---- images and versions ----

    /// `None` when the name is taken.
    pub async fn create_image(
        &self,
        name: &str,
        kind: ImageKind,
    ) -> Result<Option<Image>, StoreError> {
        let result = sqlx::query(sqlx::AssertSqlSafe(format!(
            "INSERT INTO images (id, name, kind) VALUES (?1, ?2, ?3) RETURNING {IMAGE_COLUMNS}"
        )))
        .bind(Uuid::new_v4().to_string())
        .bind(name)
        .bind(kind.as_str())
        .fetch_one(&self.pool)
        .await;
        match result {
            Ok(row) => Ok(Some(image_from_row(&row)?)),
            Err(err) if is_unique_violation(&err) => Ok(None),
            Err(err) => Err(err.into()),
        }
    }

    pub async fn images(&self) -> Result<Vec<Image>, StoreError> {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT {IMAGE_COLUMNS} FROM images ORDER BY name"
        )))
        .fetch_all(&self.pool)
        .await?
        .iter()
        .map(image_from_row)
        .collect()
    }

    /// Looks an image up by UUID or by name.
    pub async fn image(&self, key: &str) -> Result<Option<Image>, StoreError> {
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT {IMAGE_COLUMNS} FROM images WHERE id = ?1 OR name = ?1"
        )))
        .bind(key)
        .fetch_optional(&self.pool)
        .await?;
        row.as_ref().map(image_from_row).transpose()
    }

    pub async fn image_by_id(&self, id: Uuid) -> Result<Option<Image>, StoreError> {
        self.image(&id.to_string()).await
    }

    pub async fn versions(&self, image_id: Uuid) -> Result<Vec<Version>, StoreError> {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT {VERSION_COLUMNS} FROM image_versions WHERE image_id = ?1 ORDER BY number"
        )))
        .bind(image_id.to_string())
        .fetch_all(&self.pool)
        .await?
        .iter()
        .map(version_from_row)
        .collect()
    }

    pub async fn version(&self, id: Uuid) -> Result<Option<Version>, StoreError> {
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT {VERSION_COLUMNS} FROM image_versions WHERE id = ?1"
        )))
        .bind(id.to_string())
        .fetch_optional(&self.pool)
        .await?;
        row.as_ref().map(version_from_row).transpose()
    }

    pub async fn version_by_number(
        &self,
        image_id: Uuid,
        number: i64,
    ) -> Result<Option<Version>, StoreError> {
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT {VERSION_COLUMNS} FROM image_versions WHERE image_id = ?1 AND number = ?2"
        )))
        .bind(image_id.to_string())
        .bind(number)
        .fetch_optional(&self.pool)
        .await?;
        row.as_ref().map(version_from_row).transpose()
    }

    /// Records a draft version and the volume name it will use, before the
    /// volume exists.
    pub async fn insert_draft(
        &self,
        image_id: Uuid,
        source: SourceKind,
        os_build: Option<&str>,
        driver_profile: Option<&str>,
        note: Option<&str>,
        parent: Option<Uuid>,
    ) -> Result<Version, StoreError> {
        let id = Uuid::new_v4();
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "INSERT INTO image_versions \
               (id, image_id, number, source_format, architecture, os_build, driver_profile, \
                note, parent_version_id, volume_name) \
             VALUES (?1, ?2, \
               (SELECT coalesce(max(number), 0) + 1 FROM image_versions WHERE image_id = ?2), \
               ?3, 'x86_64', ?4, ?5, ?6, ?7, ?8) \
             RETURNING {VERSION_COLUMNS}"
        )))
        .bind(id.to_string())
        .bind(image_id.to_string())
        .bind(source.as_str())
        .bind(os_build)
        .bind(driver_profile)
        .bind(note)
        .bind(parent.map(|p| p.to_string()))
        .bind(version_volume_name(id))
        .fetch_one(&self.pool)
        .await?;
        version_from_row(&row)
    }

    pub async fn set_version_volume(&self, id: Uuid, uuid: &str) -> Result<(), StoreError> {
        sqlx::query("UPDATE image_versions SET volume_uuid = ?2 WHERE id = ?1")
            .bind(id.to_string())
            .bind(uuid)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// draft → validated, recording what was verified on storage.
    pub async fn validate_version(
        &self,
        id: Uuid,
        virtual_size: u64,
        layout: &str,
        blake3: &str,
        boot_files: Option<&str>,
    ) -> Result<Version, StoreError> {
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE image_versions \
               SET state = 'validated', virtual_size = ?2, partition_layout = ?3, blake3 = ?4, \
                   boot_files = ?5, validated_at = {NOW} \
             WHERE id = ?1 AND state = 'draft' AND volume_uuid IS NOT NULL \
             RETURNING {VERSION_COLUMNS}"
        )))
        .bind(id.to_string())
        .bind(i64::try_from(virtual_size).map_err(|_| StoreError::Corrupt("size".into()))?)
        .bind(layout)
        .bind(blake3)
        .bind(boot_files)
        .fetch_optional(&self.pool)
        .await?;
        row.as_ref()
            .map(version_from_row)
            .transpose()?
            .ok_or(StoreError::NotFound)
    }

    /// Marks `version` published and points its image at it, recording the
    /// move in the publication history, in one transaction. Sessions and game
    /// disks pinned to other versions are untouched.
    pub async fn publish(
        &self,
        image_id: Uuid,
        version_id: Uuid,
        action: &str,
        actor: &str,
        job_id: Option<Uuid>,
    ) -> Result<bool, StoreError> {
        // The first statement writes, so the transaction holds the write lock
        // before it reads (a read-first transaction cannot upgrade under WAL
        // once another writer committed).
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let changed = sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE image_versions \
               SET state = 'published', published_at = coalesce(published_at, {NOW}) \
             WHERE id = ?1 AND image_id = ?2 AND state IN ('validated', 'published')"
        )))
        .bind(version_id.to_string())
        .bind(image_id.to_string())
        .execute(&mut *tx)
        .await?
        .rows_affected();
        if changed == 0 {
            return Ok(false);
        }
        let previous: Option<String> =
            sqlx::query_scalar("SELECT published_version_id FROM images WHERE id = ?1")
                .bind(image_id.to_string())
                .fetch_optional(&mut *tx)
                .await?
                .flatten();
        sqlx::query("UPDATE images SET published_version_id = ?2 WHERE id = ?1")
            .bind(image_id.to_string())
            .bind(version_id.to_string())
            .execute(&mut *tx)
            .await?;
        if previous.as_deref() != Some(version_id.to_string().as_str()) {
            sqlx::query(
                "INSERT INTO image_publications \
                   (image_id, version_id, previous_id, action, actor, job_id) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            )
            .bind(image_id.to_string())
            .bind(version_id.to_string())
            .bind(previous)
            .bind(action)
            .bind(actor)
            .bind(job_id.map(|j| j.to_string()))
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(true)
    }

    /// Newest first.
    pub async fn publications(
        &self,
        image_id: Uuid,
        limit: i64,
    ) -> Result<Vec<Publication>, StoreError> {
        let rows = sqlx::query(
            "SELECT seq, version_id, previous_id, action, actor, job_id, at \
             FROM image_publications WHERE image_id = ?1 ORDER BY seq DESC LIMIT ?2",
        )
        .bind(image_id.to_string())
        .bind(limit)
        .fetch_all(&self.pool)
        .await?;
        rows.iter()
            .map(|row| {
                Ok(Publication {
                    seq: row.try_get("seq")?,
                    version_id: uuid_col(row, "version_id")?,
                    previous_id: opt_uuid_col(row, "previous_id")?,
                    action: row.try_get("action")?,
                    actor: row.try_get("actor")?,
                    job_id: opt_uuid_col(row, "job_id")?,
                    at: row.try_get("at")?,
                })
            })
            .collect()
    }

    /// The version a rollback returns to: the most recently published one,
    /// other than the current pointer, that is still published.
    pub async fn rollback_target(&self, image_id: Uuid) -> Result<Option<Version>, StoreError> {
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT {VERSION_COLUMNS} FROM image_versions v \
             WHERE v.id = (SELECT p.version_id FROM image_publications p \
                           JOIN image_versions pv ON pv.id = p.version_id \
                           WHERE p.image_id = ?1 AND pv.state = 'published' \
                             AND p.version_id IS NOT \
                                 (SELECT published_version_id FROM images WHERE id = ?1) \
                           ORDER BY p.seq DESC LIMIT 1)"
        )))
        .bind(image_id.to_string())
        .fetch_optional(&self.pool)
        .await?;
        row.as_ref().map(version_from_row).transpose()
    }

    pub async fn version_references(&self, id: Uuid) -> Result<VersionReferences, StoreError> {
        let row = sqlx::query(
            "SELECT \
               EXISTS (SELECT 1 FROM images WHERE published_version_id = ?1) AS pointer, \
               (SELECT count(*) FROM storage_sessions WHERE version_id = ?1 AND state <> 'removed') AS sessions, \
               (SELECT count(*) FROM snapshots WHERE version_id = ?1 AND state <> 'deleted') AS snapshots, \
               (SELECT count(*) FROM clients WHERE version_id = ?1) AS pins, \
               (SELECT count(*) FROM game_disks WHERE version_id = ?1 AND state <> 'removed') AS games, \
               (SELECT count(*) FROM client_games WHERE version_id = ?1) AS game_pins",
        )
        .bind(id.to_string())
        .fetch_one(&self.pool)
        .await?;
        Ok(VersionReferences {
            published_pointer: row.try_get::<i64, _>("pointer")? != 0,
            live_sessions: row.try_get("sessions")?,
            snapshots: row.try_get("snapshots")?,
            pinned_clients: row.try_get("pins")?,
            live_game_disks: row.try_get("games")?,
            pinned_game_assignments: row.try_get("game_pins")?,
        })
    }

    /// Retires a version if nothing references it. Returns the version as
    /// retired, or `None` when a reference (or its state) prevented it.
    pub async fn retire(&self, id: Uuid, reason: &str) -> Result<Option<Version>, StoreError> {
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE image_versions \
               SET state = 'retired', retired_at = {NOW}, retired_reason = ?2 \
             WHERE id = ?1 AND state <> 'retired' \
               AND NOT EXISTS (SELECT 1 FROM images WHERE published_version_id = ?1) \
               AND NOT EXISTS (SELECT 1 FROM storage_sessions WHERE version_id = ?1 AND state <> 'removed') \
               AND NOT EXISTS (SELECT 1 FROM snapshots WHERE version_id = ?1 AND state <> 'deleted') \
               AND NOT EXISTS (SELECT 1 FROM clients WHERE version_id = ?1) \
               AND NOT EXISTS (SELECT 1 FROM game_disks WHERE version_id = ?1 AND state <> 'removed') \
               AND NOT EXISTS (SELECT 1 FROM client_games WHERE version_id = ?1) \
             RETURNING {VERSION_COLUMNS}"
        )))
        .bind(id.to_string())
        .bind(reason)
        .fetch_optional(&self.pool)
        .await?;
        row.as_ref().map(version_from_row).transpose()
    }

    /// Clears a retired version's backend identity once its volume is gone.
    pub async fn clear_version_volume(&self, id: Uuid) -> Result<(), StoreError> {
        sqlx::query(
            "UPDATE image_versions SET volume_uuid = NULL WHERE id = ?1 AND state = 'retired'",
        )
        .bind(id.to_string())
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    // ---- sessions ----

    pub async fn live_session(&self, client_id: Uuid) -> Result<Option<Session>, StoreError> {
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT {SESSION_COLUMNS} FROM storage_sessions \
             WHERE client_id = ?1 AND state <> 'removed'"
        )))
        .bind(client_id.to_string())
        .fetch_optional(&self.pool)
        .await?;
        row.as_ref().map(session_from_row).transpose()
    }

    pub async fn session(&self, id: Uuid) -> Result<Option<Session>, StoreError> {
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT {SESSION_COLUMNS} FROM storage_sessions WHERE id = ?1"
        )))
        .bind(id.to_string())
        .fetch_optional(&self.pool)
        .await?;
        row.as_ref().map(session_from_row).transpose()
    }

    pub async fn live_sessions(&self) -> Result<Vec<Session>, StoreError> {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT {SESSION_COLUMNS} FROM storage_sessions WHERE state <> 'removed' \
             ORDER BY created_at"
        )))
        .fetch_all(&self.pool)
        .await?
        .iter()
        .map(session_from_row)
        .collect()
    }

    /// Records the intent to create a session. Fails (returns `None`) unless
    /// the version is bootable and the client has no live session; the
    /// partial unique indexes back this up.
    pub async fn insert_session(
        &self,
        new: &NewSession<'_>,
    ) -> Result<Option<Session>, StoreError> {
        let result = sqlx::query(sqlx::AssertSqlSafe(format!(
            "INSERT INTO storage_sessions \
               (id, client_id, version_id, writeback, state, volume_name, target_name, \
                initiator_iqn, chap_user, chap_secret, restored_from) \
             SELECT ?1, ?2, ?3, ?4, 'provisioning', ?5, ?5, ?6, ?7, ?8, ?9 \
             WHERE EXISTS (SELECT 1 FROM image_versions \
                           WHERE id = ?3 AND state IN ('validated', 'published')) \
             RETURNING {SESSION_COLUMNS}"
        )))
        .bind(new.id.to_string())
        .bind(new.client_id.to_string())
        .bind(new.version_id.to_string())
        .bind(new.writeback.as_str())
        .bind(session_volume_name(new.id))
        .bind(new.initiator_iqn)
        .bind(new.chap_user)
        .bind(new.chap_secret)
        .bind(new.restored_from.map(|r| r.to_string()))
        .fetch_optional(&self.pool)
        .await;
        match result {
            Ok(row) => row.as_ref().map(session_from_row).transpose(),
            Err(err) if is_unique_violation(&err) => Ok(None),
            Err(err) => Err(err.into()),
        }
    }

    pub async fn set_session_volume(&self, id: Uuid, uuid: &str) -> Result<(), StoreError> {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE storage_sessions SET volume_uuid = ?2, updated_at = {NOW} WHERE id = ?1"
        )))
        .bind(id.to_string())
        .bind(uuid)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn set_session_target(&self, id: Uuid, iqn: &str) -> Result<(), StoreError> {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE storage_sessions SET target_iqn = ?2, updated_at = {NOW} WHERE id = ?1"
        )))
        .bind(id.to_string())
        .bind(iqn)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Moves a live session to `state` (not `removed`; see
    /// [`Self::remove_session`]).
    pub async fn set_session_state(
        &self,
        id: Uuid,
        state: SessionState,
        detail: Option<&str>,
    ) -> Result<Session, StoreError> {
        debug_assert_ne!(state, SessionState::Removed);
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE storage_sessions SET state = ?2, detail = ?3, updated_at = {NOW} \
             WHERE id = ?1 AND state <> 'removed' \
             RETURNING {SESSION_COLUMNS}"
        )))
        .bind(id.to_string())
        .bind(state.as_str())
        .bind(detail)
        .fetch_optional(&self.pool)
        .await?;
        row.as_ref()
            .map(session_from_row)
            .transpose()?
            .ok_or(StoreError::NotFound)
    }

    pub async fn remove_session(&self, id: Uuid, detail: Option<&str>) -> Result<(), StoreError> {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE storage_sessions \
               SET state = 'removed', removed_at = {NOW}, updated_at = {NOW}, detail = ?2 \
             WHERE id = ?1 AND state <> 'removed'"
        )))
        .bind(id.to_string())
        .bind(detail)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn record_boot(&self, id: Uuid) -> Result<Session, StoreError> {
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE storage_sessions \
               SET boot_count = boot_count + 1, last_boot_at = {NOW}, updated_at = {NOW} \
             WHERE id = ?1 RETURNING {SESSION_COLUMNS}"
        )))
        .bind(id.to_string())
        .fetch_one(&self.pool)
        .await?;
        session_from_row(&row)
    }

    // ---- snapshots ----

    pub async fn insert_snapshot(
        &self,
        id: Uuid,
        session: &Session,
        label: Option<&str>,
        keep: bool,
    ) -> Result<Snapshot, StoreError> {
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "INSERT INTO snapshots \
               (id, client_id, session_id, version_id, state, volume_name, label, keep) \
             VALUES (?1, ?2, ?3, ?4, 'creating', ?5, ?6, ?7) \
             RETURNING {SNAPSHOT_COLUMNS}"
        )))
        .bind(id.to_string())
        .bind(session.client_id.to_string())
        .bind(session.id.to_string())
        .bind(session.version_id.to_string())
        .bind(snapshot_volume_name(id))
        .bind(label)
        .bind(i64::from(keep))
        .fetch_one(&self.pool)
        .await?;
        snapshot_from_row(&row)
    }

    pub async fn set_snapshot(
        &self,
        id: Uuid,
        state: SnapshotState,
        volume_uuid: Option<&str>,
    ) -> Result<(), StoreError> {
        let deleted = state == SnapshotState::Deleted;
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE snapshots \
               SET state = ?2, volume_uuid = coalesce(?3, volume_uuid), \
                   deleted_at = CASE WHEN ?4 THEN {NOW} ELSE NULL END \
             WHERE id = ?1"
        )))
        .bind(id.to_string())
        .bind(state.as_str())
        .bind(volume_uuid)
        .bind(deleted)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn snapshot(&self, id: Uuid) -> Result<Option<Snapshot>, StoreError> {
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT {SNAPSHOT_COLUMNS} FROM snapshots WHERE id = ?1"
        )))
        .bind(id.to_string())
        .fetch_optional(&self.pool)
        .await?;
        row.as_ref().map(snapshot_from_row).transpose()
    }

    /// A client's snapshots that still exist (or may), oldest first.
    pub async fn snapshots(&self, client_id: Uuid) -> Result<Vec<Snapshot>, StoreError> {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT {SNAPSHOT_COLUMNS} FROM snapshots \
             WHERE client_id = ?1 AND state <> 'deleted' ORDER BY created_at, id"
        )))
        .bind(client_id.to_string())
        .fetch_all(&self.pool)
        .await?
        .iter()
        .map(snapshot_from_row)
        .collect()
    }

    pub async fn unsettled_snapshots(&self) -> Result<Vec<Snapshot>, StoreError> {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT {SNAPSHOT_COLUMNS} FROM snapshots \
             WHERE state IN ('creating', 'deleting', 'unknown') ORDER BY created_at"
        )))
        .fetch_all(&self.pool)
        .await?
        .iter()
        .map(snapshot_from_row)
        .collect()
    }

    // ---- audit ----

    #[allow(clippy::too_many_arguments)]
    pub async fn audit(
        &self,
        actor: &str,
        action: &str,
        resource: &str,
        outcome: &str,
        correlation_id: &str,
        job_id: Option<Uuid>,
        detail: Option<&str>,
    ) -> Result<(), StoreError> {
        sqlx::query(
            "INSERT INTO audit_log (actor, action, resource, outcome, correlation_id, job_id, detail) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        )
        .bind(actor)
        .bind(action)
        .bind(resource)
        .bind(outcome)
        .bind(correlation_id)
        .bind(job_id.map(|j| j.to_string()))
        .bind(detail)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Newest first. `correlation_id` narrows to one request's trail.
    pub async fn audit_log(
        &self,
        limit: i64,
        correlation_id: Option<&str>,
    ) -> Result<Vec<AuditEntry>, StoreError> {
        let rows = sqlx::query(
            "SELECT seq, at, actor, action, resource, outcome, correlation_id, job_id, detail \
             FROM audit_log WHERE ?2 IS NULL OR correlation_id = ?2 \
             ORDER BY seq DESC LIMIT ?1",
        )
        .bind(limit)
        .bind(correlation_id)
        .fetch_all(&self.pool)
        .await?;
        rows.iter()
            .map(|row| {
                Ok(AuditEntry {
                    seq: row.try_get("seq")?,
                    at: row.try_get("at")?,
                    actor: row.try_get("actor")?,
                    action: row.try_get("action")?,
                    resource: row.try_get("resource")?,
                    outcome: row.try_get("outcome")?,
                    correlation_id: row.try_get("correlation_id")?,
                    job_id: opt_uuid_col(row, "job_id")?,
                    detail: row.try_get("detail")?,
                })
            })
            .collect()
    }
}
