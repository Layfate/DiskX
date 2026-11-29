//! GameDisk: shared game bases with private writes.
//!
//! A game image's versions are read-only bases, like system images. An
//! enrolled client is assigned games, each at a LUN (1 to 7). When it boots its
//! system disk, every assigned game gets a private writable thin snapshot of
//! the game version (a *game disk*), exported as that LUN of the client's own
//! target, next to the system disk at LUN 0. The operating system sees one
//! extra disk per game through the same iSCSI session; no initiator setup in
//! the guest is needed.
//!
//! Game disks follow the system-session rules: `disposable` disks are
//! replaced at the next boot (and so pick up a newly published version),
//! `persistent` and `maintenance` disks keep their version and data until an
//! operator resets them. A client that is still logged in keeps every LUN it
//! has: removing or remapping one waits for a verified detach. A problem with
//! one game never blocks the system disk: the game is skipped, and the boot
//! script says why.

use serde::{Deserialize, Serialize};
use sqlx::sqlite::SqliteRow;
use sqlx::Row;
use uuid::Uuid;

use diskora_storage::{ErrorCode, LunMapping, TargetName, VolumeInfo, VolumeName, VolumeRef};

use super::catalog::{
    game_disk_volume_name, opt_uuid_col, uuid_col, Catalog, ImageKind, Session, SessionState, NOW,
};
use super::{client_resource, OpError, OpResult, StorageService, BOOT_ACTOR};
use crate::db::{Client, StoreError, Writeback};

/// Which game an enrolled client gets, and where.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GameAssignment {
    pub client_id: Uuid,
    pub image_id: Uuid,
    pub lun: u8,
    /// An explicit pin; otherwise new game disks use the published version.
    pub version_id: Option<Uuid>,
    pub writeback: Writeback,
    pub created_at: String,
    pub updated_at: String,
}

const ASSIGNMENT_COLUMNS: &str =
    "client_id, image_id, lun, version_id, writeback, created_at, updated_at";

fn assignment_from_row(row: &SqliteRow) -> Result<GameAssignment, StoreError> {
    let lun: i64 = row.try_get("lun")?;
    let writeback: String = row.try_get("writeback")?;
    Ok(GameAssignment {
        client_id: uuid_col(row, "client_id")?,
        image_id: uuid_col(row, "image_id")?,
        lun: u8::try_from(lun).map_err(|_| StoreError::Corrupt(format!("LUN {lun}")))?,
        version_id: opt_uuid_col(row, "version_id")?,
        writeback: Writeback::from_db(&writeback)?,
        created_at: row.try_get("created_at")?,
        updated_at: row.try_get("updated_at")?,
    })
}

/// A client's private writable overlay of one game version.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GameDisk {
    pub id: Uuid,
    pub client_id: Uuid,
    pub image_id: Uuid,
    pub version_id: Uuid,
    pub writeback: Writeback,
    pub state: SessionState,
    pub volume_name: String,
    pub volume_uuid: Option<String>,
    pub boot_count: i64,
    pub detail: Option<String>,
    pub created_at: String,
    pub updated_at: String,
    pub last_boot_at: Option<String>,
    pub removed_at: Option<String>,
}

impl GameDisk {
    pub fn volume(&self) -> Result<VolumeName, StoreError> {
        VolumeName::parse(&self.volume_name)
            .map_err(|e| StoreError::Corrupt(format!("game disk {}: {e}", self.id)))
    }

    pub fn volume_ref(&self) -> Result<Option<VolumeRef>, StoreError> {
        let name = self.volume()?;
        Ok(self
            .volume_uuid
            .clone()
            .map(|uuid| VolumeRef { name, uuid }))
    }
}

const DISK_COLUMNS: &str = "id, client_id, image_id, version_id, writeback, state, volume_name, \
    volume_uuid, boot_count, detail, created_at, updated_at, last_boot_at, removed_at";

fn disk_from_row(row: &SqliteRow) -> Result<GameDisk, StoreError> {
    let state: String = row.try_get("state")?;
    let writeback: String = row.try_get("writeback")?;
    Ok(GameDisk {
        id: uuid_col(row, "id")?,
        client_id: uuid_col(row, "client_id")?,
        image_id: uuid_col(row, "image_id")?,
        version_id: uuid_col(row, "version_id")?,
        writeback: Writeback::from_db(&writeback)?,
        state: SessionState::from_db(&state)?,
        volume_name: row.try_get("volume_name")?,
        volume_uuid: row.try_get("volume_uuid")?,
        boot_count: row.try_get("boot_count")?,
        detail: row.try_get("detail")?,
        created_at: row.try_get("created_at")?,
        updated_at: row.try_get("updated_at")?,
        last_boot_at: row.try_get("last_boot_at")?,
        removed_at: row.try_get("removed_at")?,
    })
}

fn is_unique_violation(err: &sqlx::Error) -> bool {
    matches!(err, sqlx::Error::Database(db) if db.is_unique_violation())
}

/// Why a game assignment was refused.
#[derive(Debug)]
pub enum AssignError {
    ClientNotFound,
    NotEnrolled,
    /// Another game already uses this LUN on the client.
    LunTaken(u8),
    Store(StoreError),
}

impl From<StoreError> for AssignError {
    fn from(err: StoreError) -> Self {
        Self::Store(err)
    }
}

impl From<sqlx::Error> for AssignError {
    fn from(err: sqlx::Error) -> Self {
        Self::Store(err.into())
    }
}

impl Catalog {
    // ---- assignments ----

    /// A client's game assignments, by LUN.
    pub async fn client_games(&self, client_id: Uuid) -> Result<Vec<GameAssignment>, StoreError> {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT {ASSIGNMENT_COLUMNS} FROM client_games WHERE client_id = ?1 ORDER BY lun"
        )))
        .bind(client_id.to_string())
        .fetch_all(self.pool())
        .await?
        .iter()
        .map(assignment_from_row)
        .collect()
    }

    /// Adds or replaces the client's assignment of a game image. The caller
    /// checked that the image is a game and the pin a bootable version of it;
    /// the catalog's triggers check again.
    pub async fn set_client_game(
        &self,
        client_id: Uuid,
        image_id: Uuid,
        lun: u8,
        version_id: Option<Uuid>,
        writeback: Writeback,
    ) -> Result<GameAssignment, AssignError> {
        // One statement: the enrollment check is part of the write.
        let result = sqlx::query(sqlx::AssertSqlSafe(format!(
            "INSERT INTO client_games (client_id, image_id, lun, version_id, writeback) \
             SELECT ?1, ?2, ?3, ?4, ?5 \
             WHERE EXISTS (SELECT 1 FROM clients WHERE id = ?1 AND state = 'enrolled') \
             ON CONFLICT (client_id, image_id) DO UPDATE \
               SET lun = excluded.lun, version_id = excluded.version_id, \
                   writeback = excluded.writeback, updated_at = {NOW} \
             RETURNING {ASSIGNMENT_COLUMNS}"
        )))
        .bind(client_id.to_string())
        .bind(image_id.to_string())
        .bind(i64::from(lun))
        .bind(version_id.map(|v| v.to_string()))
        .bind(writeback.as_str())
        .fetch_optional(self.pool())
        .await;
        match result {
            Ok(Some(row)) => Ok(assignment_from_row(&row)?),
            Ok(None) => {
                let exists: Option<i64> = sqlx::query_scalar("SELECT 1 FROM clients WHERE id = ?1")
                    .bind(client_id.to_string())
                    .fetch_optional(self.pool())
                    .await?;
                Err(if exists.is_some() {
                    AssignError::NotEnrolled
                } else {
                    AssignError::ClientNotFound
                })
            }
            Err(err) if is_unique_violation(&err) => Err(AssignError::LunTaken(lun)),
            Err(err) => Err(err.into()),
        }
    }

    /// True when an assignment was removed. The game disk, if any, is settled
    /// at the client's next boot or reset.
    pub async fn delete_client_game(
        &self,
        client_id: Uuid,
        image_id: Uuid,
    ) -> Result<bool, StoreError> {
        Ok(
            sqlx::query("DELETE FROM client_games WHERE client_id = ?1 AND image_id = ?2")
                .bind(client_id.to_string())
                .bind(image_id.to_string())
                .execute(self.pool())
                .await?
                .rows_affected()
                > 0,
        )
    }

    // ---- game disks ----

    pub async fn live_game_disks(&self, client_id: Uuid) -> Result<Vec<GameDisk>, StoreError> {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT {DISK_COLUMNS} FROM game_disks \
             WHERE client_id = ?1 AND state <> 'removed' ORDER BY created_at, id"
        )))
        .bind(client_id.to_string())
        .fetch_all(self.pool())
        .await?
        .iter()
        .map(disk_from_row)
        .collect()
    }

    pub async fn all_live_game_disks(&self) -> Result<Vec<GameDisk>, StoreError> {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT {DISK_COLUMNS} FROM game_disks WHERE state <> 'removed' ORDER BY created_at, id"
        )))
        .fetch_all(self.pool())
        .await?
        .iter()
        .map(disk_from_row)
        .collect()
    }

    pub async fn game_disk(&self, id: Uuid) -> Result<Option<GameDisk>, StoreError> {
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT {DISK_COLUMNS} FROM game_disks WHERE id = ?1"
        )))
        .bind(id.to_string())
        .fetch_optional(self.pool())
        .await?;
        row.as_ref().map(disk_from_row).transpose()
    }

    /// Records the intent to create a game disk. `None` unless the version is
    /// bootable and the client has no live disk of this game (and, for
    /// maintenance, nobody else has a maintenance disk of the version).
    pub async fn insert_game_disk(
        &self,
        id: Uuid,
        client_id: Uuid,
        image_id: Uuid,
        version_id: Uuid,
        writeback: Writeback,
    ) -> Result<Option<GameDisk>, StoreError> {
        let result = sqlx::query(sqlx::AssertSqlSafe(format!(
            "INSERT INTO game_disks (id, client_id, image_id, version_id, writeback, state, volume_name) \
             SELECT ?1, ?2, ?3, ?4, ?5, 'provisioning', ?6 \
             WHERE EXISTS (SELECT 1 FROM image_versions \
                           WHERE id = ?4 AND image_id = ?3 AND state IN ('validated', 'published')) \
             RETURNING {DISK_COLUMNS}"
        )))
        .bind(id.to_string())
        .bind(client_id.to_string())
        .bind(image_id.to_string())
        .bind(version_id.to_string())
        .bind(writeback.as_str())
        .bind(game_disk_volume_name(id))
        .fetch_optional(self.pool())
        .await;
        match result {
            Ok(row) => row.as_ref().map(disk_from_row).transpose(),
            Err(err) if is_unique_violation(&err) => Ok(None),
            Err(err) => Err(err.into()),
        }
    }

    pub async fn set_game_disk_volume(&self, id: Uuid, uuid: &str) -> Result<(), StoreError> {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE game_disks SET volume_uuid = ?2, updated_at = {NOW} WHERE id = ?1"
        )))
        .bind(id.to_string())
        .bind(uuid)
        .execute(self.pool())
        .await?;
        Ok(())
    }

    pub async fn set_game_disk_state(
        &self,
        id: Uuid,
        state: SessionState,
        detail: Option<&str>,
    ) -> Result<GameDisk, StoreError> {
        debug_assert_ne!(state, SessionState::Removed);
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE game_disks SET state = ?2, detail = ?3, updated_at = {NOW} \
             WHERE id = ?1 AND state <> 'removed' RETURNING {DISK_COLUMNS}"
        )))
        .bind(id.to_string())
        .bind(state.as_str())
        .bind(detail)
        .fetch_optional(self.pool())
        .await?;
        row.as_ref()
            .map(disk_from_row)
            .transpose()?
            .ok_or(StoreError::NotFound)
    }

    pub async fn remove_game_disk(&self, id: Uuid, detail: Option<&str>) -> Result<(), StoreError> {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE game_disks \
               SET state = 'removed', removed_at = {NOW}, updated_at = {NOW}, detail = ?2 \
             WHERE id = ?1 AND state <> 'removed'"
        )))
        .bind(id.to_string())
        .bind(detail)
        .execute(self.pool())
        .await?;
        Ok(())
    }

    pub async fn record_game_boot(&self, id: Uuid) -> Result<(), StoreError> {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE game_disks \
               SET boot_count = boot_count + 1, last_boot_at = {NOW}, updated_at = {NOW} \
             WHERE id = ?1"
        )))
        .bind(id.to_string())
        .execute(self.pool())
        .await?;
        Ok(())
    }
}

/// A game disk the boot exports, and what it holds.
#[derive(Debug, Clone)]
pub struct ExportedGame {
    pub lun: u8,
    pub disk: GameDisk,
    pub image_name: String,
    pub version_number: i64,
}

impl ExportedGame {
    pub fn mapping(&self) -> OpResult<LunMapping> {
        let volume = self
            .disk
            .volume_ref()?
            .ok_or_else(|| OpError::state("game disk volume identity is not recorded"))?;
        Ok(LunMapping {
            lun: self.lun,
            volume,
        })
    }
}

/// One game as the boot script reports it.
#[derive(Debug, Clone, Serialize)]
pub struct GameLun {
    pub lun: u8,
    pub image_name: String,
    pub version_number: i64,
    pub writeback: Writeback,
}

impl StorageService {
    /// Settles the client's game disks for this boot and returns the ones to
    /// export. Stale disposable disks are unmapped from `session`'s target
    /// (which needs the client logged out) and removed; missing ones are
    /// created. Games that cannot be served are skipped with a note. The
    /// caller holds the client lock and has settled `session`.
    pub(crate) async fn prepare_games(
        &self,
        client: &Client,
        session: &Session,
        notes: &mut Vec<String>,
    ) -> OpResult<Vec<ExportedGame>> {
        let assignments = self.catalog.client_games(client.id).await?;
        let mut live = Vec::new();
        for disk in self.catalog.live_game_disks(client.id).await? {
            let disk = if disk.state == SessionState::Ready {
                disk
            } else {
                self.reconcile_game_disk(disk).await?
            };
            if disk.state != SessionState::Removed {
                live.push(disk);
            }
        }
        let mut keep: Vec<(GameAssignment, GameDisk)> = Vec::new();
        let mut stale: Vec<GameDisk> = Vec::new();
        let mut wanted: Vec<(GameAssignment, Uuid)> = Vec::new();
        for a in assignments {
            let Some(image) = self.catalog.image_by_id(a.image_id).await? else {
                continue;
            };
            let desired = a.version_id.or(image.published_version_id);
            let current = live
                .iter()
                .position(|d| d.image_id == a.image_id)
                .map(|i| live.remove(i));
            if let Some(disk) = current {
                if disk.state == SessionState::Unknown {
                    notes.push(format!(
                        "game {} skipped: disk {} needs recovery",
                        image.name, disk.id
                    ));
                    continue;
                }
                let outdated = Some(disk.version_id) != desired || disk.writeback != a.writeback;
                if disk.writeback == Writeback::Disposable && (disk.boot_count > 0 || outdated) {
                    stale.push(disk);
                } else {
                    if outdated {
                        tracing::warn!(client.id = %client.id, disk = %disk.id, game = %image.name,
                            "game assignment changed; the existing game disk is kept until reset");
                    }
                    keep.push((a, disk));
                    continue;
                }
            }
            match desired {
                Some(version) => wanted.push((a, version)),
                None => notes.push(format!("game {} has no published version", image.name)),
            }
        }
        // Unassigned leftovers: disposable ones go; kept data waits for a reset.
        stale.extend(
            live.into_iter()
                .filter(|d| d.writeback == Writeback::Disposable),
        );

        if !stale.is_empty() {
            // Unmap first: a volume is removed only once no LUN exports it.
            let mut exported = Vec::new();
            for (a, d) in &keep {
                exported.push(self.exported(a, d).await?);
            }
            self.export_with(session, &exported).await?;
            for disk in &stale {
                if let Err(err) = self
                    .discard_game_disk(disk, BOOT_ACTOR, "replaced at boot")
                    .await
                {
                    tracing::warn!(disk = %disk.id, error = %err, "stale game disk kept");
                }
            }
        }
        for (a, version) in wanted {
            match self.provision_game_disk(client, &a, version).await {
                Ok(disk) => keep.push((a, disk)),
                Err(err) => {
                    let name = self
                        .catalog
                        .image_by_id(a.image_id)
                        .await?
                        .map_or_else(|| a.image_id.to_string(), |i| i.name);
                    notes.push(format!("game {name} skipped: {}", err.message));
                }
            }
        }
        let mut out = Vec::with_capacity(keep.len());
        for (a, d) in &keep {
            out.push(self.exported(a, d).await?);
        }
        out.sort_by_key(|g| g.lun);
        Ok(out)
    }

    async fn exported(&self, a: &GameAssignment, disk: &GameDisk) -> OpResult<ExportedGame> {
        let version = self
            .catalog
            .version(disk.version_id)
            .await?
            .ok_or_else(|| OpError::not_found("game version"))?;
        let image = self
            .catalog
            .image_by_id(disk.image_id)
            .await?
            .ok_or_else(|| OpError::not_found("game image"))?;
        Ok(ExportedGame {
            lun: a.lun,
            disk: disk.clone(),
            image_name: image.name,
            version_number: version.number,
        })
    }

    /// Sets `session`'s export to LUN 0 plus `games`. Removing or remapping a
    /// LUN while the client is logged in answers `session_attached`.
    pub(crate) async fn export_with(
        &self,
        session: &Session,
        games: &[ExportedGame],
    ) -> OpResult<diskora_storage::TargetInfo> {
        let volume = session
            .volume_ref()?
            .ok_or_else(|| OpError::state("session volume identity is not recorded"))?;
        let initiator = diskora_storage::Iqn::parse(&session.initiator_iqn)
            .map_err(|e| OpError::new("catalog_unavailable", e.to_string()))?;
        let chap = diskora_storage::ChapCredentials::new(
            session.chap_user.clone(),
            session.chap_secret.clone(),
        )
        .map_err(|e| OpError::new("catalog_unavailable", e.to_string()))?;
        let luns = games
            .iter()
            .map(ExportedGame::mapping)
            .collect::<OpResult<Vec<_>>>()?;
        let target = self
            .storage
            .target_ensure(&session.target()?, &volume, &initiator, &chap, &luns)
            .await
            .map_err(|err| {
                if err.is(ErrorCode::Busy) {
                    OpError::new(
                        "session_attached",
                        format!(
                            "the client is logged in to session {}; its game disks change \
                             after it logs out: {err}",
                            session.id
                        ),
                    )
                } else {
                    OpError::from(err)
                }
            })?;
        if session.target_iqn.as_deref() != Some(target.iqn.as_str()) {
            self.catalog
                .set_session_target(session.id, target.iqn.as_str())
                .await?;
        }
        Ok(target)
    }

    async fn provision_game_disk(
        &self,
        client: &Client,
        a: &GameAssignment,
        version_id: Uuid,
    ) -> OpResult<GameDisk> {
        let version = self
            .catalog
            .version(version_id)
            .await?
            .filter(|v| v.image_id == a.image_id)
            .ok_or_else(|| OpError::not_found("game version"))?;
        if !version.bootable() {
            return Err(OpError::state(format!(
                "version {} is {}",
                version.number, version.state
            )));
        }
        let source = version
            .volume_ref()?
            .ok_or_else(|| OpError::state("the game base's identity is not recorded"))?;
        self.admit(0).await?;
        let id = Uuid::new_v4();
        let disk = self
            .catalog
            .insert_game_disk(id, client.id, a.image_id, version_id, a.writeback)
            .await?
            .ok_or_else(|| {
                OpError::state(
                    "the client already has this game, the version stopped being bootable, \
                     or another client holds its maintenance disk",
                )
            })?;
        let resource = format!("game-disk:{id}");
        let correlation = id.to_string();
        let audit = |outcome: &'static str, detail: Option<String>| {
            let resource = resource.clone();
            let correlation = correlation.clone();
            async move {
                let _ = self
                    .catalog
                    .audit(
                        BOOT_ACTOR,
                        "game_disk.provision",
                        &resource,
                        outcome,
                        &correlation,
                        None,
                        detail.as_deref(),
                    )
                    .await;
            }
        };
        audit("requested", None).await;
        match self.storage.volume_snapshot(&source, &disk.volume()?).await {
            Ok(info) => self.catalog.set_game_disk_volume(id, &info.uuid).await?,
            Err(err) => {
                let err = OpError::from(err);
                let settled = self.reconcile_game_disk(disk).await?;
                audit("failed", Some(err.to_string())).await;
                self.emit(
                    "game_disk",
                    id,
                    settled.state.as_str(),
                    Some(err.code.to_owned()),
                );
                return Err(err);
            }
        }
        let disk = self
            .catalog
            .set_game_disk_state(id, SessionState::Ready, None)
            .await?;
        audit("succeeded", Some(format!("version {}", version.number))).await;
        tracing::info!(client.id = %client.id, disk = %id, version = version.number,
            writeback = %a.writeback, lun = a.lun, "game disk provisioned");
        self.emit("game_disk", id, "ready", None);
        Ok(disk)
    }

    /// Removes a game disk that no LUN exports any more. The caller holds the
    /// client lock.
    pub(crate) async fn discard_game_disk(
        &self,
        disk: &GameDisk,
        actor: &str,
        why: &str,
    ) -> OpResult<()> {
        let resource = format!("game-disk:{}", disk.id);
        let correlation = Uuid::new_v4().to_string();
        let audit = |outcome: &'static str, detail: Option<String>| {
            let (resource, correlation) = (resource.clone(), correlation.clone());
            async move {
                let _ = self
                    .catalog
                    .audit(
                        actor,
                        "game_disk.discard",
                        &resource,
                        outcome,
                        &correlation,
                        None,
                        detail.as_deref(),
                    )
                    .await;
            }
        };
        audit("requested", Some(why.to_owned())).await;
        self.catalog
            .set_game_disk_state(disk.id, SessionState::Resetting, Some(why))
            .await?;
        let Some(volume) = disk.volume_ref()? else {
            let err = OpError::new(
                "ownership_unknown",
                "the game disk volume's UUID was never recorded",
            );
            self.catalog
                .set_game_disk_state(disk.id, SessionState::Unknown, Some(&err.message))
                .await?;
            audit("failed", Some(err.to_string())).await;
            return Err(err);
        };
        match self.storage.volume_remove(&volume).await {
            Ok(()) => {}
            Err(err) if err.is(ErrorCode::NotFound) => {}
            Err(err) if err.is(ErrorCode::Busy) => {
                self.catalog
                    .set_game_disk_state(disk.id, SessionState::Ready, Some("still exported"))
                    .await?;
                let err = OpError::new(
                    "session_attached",
                    format!("game disk {} is still exported: {err}", disk.id),
                );
                audit("failed", Some(err.to_string())).await;
                return Err(err);
            }
            Err(err) => {
                let err = OpError::from(err);
                self.catalog
                    .set_game_disk_state(
                        disk.id,
                        SessionState::Unknown,
                        Some(&format!("remove failed: {err}")),
                    )
                    .await?;
                self.emit("game_disk", disk.id, "unknown", Some(err.code.to_owned()));
                audit("failed", Some(err.to_string())).await;
                return Err(err);
            }
        }
        self.catalog.remove_game_disk(disk.id, Some(why)).await?;
        audit("succeeded", None).await;
        self.emit("game_disk", disk.id, "removed", None);
        tracing::info!(disk = %disk.id, client.id = %disk.client_id, why, "game disk discarded");
        Ok(())
    }

    /// Takes one game disk out of the client's export without touching the
    /// others. A powered-off client has no export to change; a logged-in one
    /// answers `session_attached`. The caller holds the client lock.
    pub(crate) async fn unexport_game(&self, client_id: Uuid, disk_id: Uuid) -> OpResult<()> {
        let Some(session) = self.catalog.live_session(client_id).await? else {
            return Ok(());
        };
        if session.state != SessionState::Ready {
            return Ok(());
        }
        let target: TargetName = session.target()?;
        match self.storage.target_sessions(&target).await {
            Err(err) if err.is(ErrorCode::NotFound) => return Ok(()),
            Err(err) => return Err(err.into()),
            Ok(list) if !list.is_empty() => {
                return Err(OpError::new(
                    "session_attached",
                    format!(
                        "the client is still logged in to session {}; shut it down first",
                        session.id
                    ),
                ))
            }
            Ok(_) => {}
        }
        let assignments = self.catalog.client_games(client_id).await?;
        let mut remaining = Vec::new();
        for disk in self.catalog.live_game_disks(client_id).await? {
            if disk.id == disk_id || disk.state != SessionState::Ready {
                continue;
            }
            if let Some(a) = assignments.iter().find(|a| a.image_id == disk.image_id) {
                remaining.push(self.exported(a, &disk).await?);
            }
        }
        self.export_with(&session, &remaining).await?;
        Ok(())
    }

    /// Discards every game disk of a client whose export is gone. Returns the
    /// discarded ids. The caller holds the client lock.
    pub(crate) async fn discard_client_games(
        &self,
        client_id: Uuid,
        actor: &str,
        why: &str,
    ) -> OpResult<Vec<Uuid>> {
        let mut out = Vec::new();
        for disk in self.catalog.live_game_disks(client_id).await? {
            let disk = if disk.state == SessionState::Ready {
                disk
            } else {
                self.reconcile_game_disk(disk).await?
            };
            match disk.state {
                SessionState::Removed => continue,
                SessionState::Unknown => {
                    return Err(OpError::new(
                        "session_unknown",
                        format!(
                            "game disk {} needs recovery first: {}",
                            disk.id,
                            disk.detail.as_deref().unwrap_or("backend state unknown")
                        ),
                    ))
                }
                _ => {}
            }
            self.discard_game_disk(&disk, actor, why).await?;
            out.push(disk.id);
        }
        Ok(out)
    }

    // ---- reconciliation ----

    pub async fn reconcile_game_disk(&self, disk: GameDisk) -> OpResult<GameDisk> {
        let volumes = self.storage.volume_list().await?;
        self.reconcile_game_with(disk, &volumes).await
    }

    pub(crate) async fn reconcile_game_with(
        &self,
        disk: GameDisk,
        volumes: &[VolumeInfo],
    ) -> OpResult<GameDisk> {
        let name = disk.volume()?;
        let ours = match (volumes.iter().find(|v| v.name == name), &disk.volume_uuid) {
            (None, _) => None,
            (Some(v), Some(uuid)) => Some(&v.uuid == uuid),
            (Some(_), None) => Some(false),
        };
        let (state, detail) = match (disk.state, ours) {
            (SessionState::Removed, _) => return Ok(disk),
            (_, Some(false)) => (
                SessionState::Unknown,
                Some(if disk.volume_uuid.is_some() {
                    format!("{name} exists with a different UUID")
                } else {
                    format!("{name} exists but its UUID was never recorded; adopt or forget it")
                }),
            ),
            (_, Some(true)) => (SessionState::Ready, None),
            (SessionState::Unknown, None) if disk.writeback != Writeback::Disposable => (
                SessionState::Unknown,
                disk.detail
                    .clone()
                    .or_else(|| Some(format!("{name} is missing from the pool"))),
            ),
            (
                SessionState::Provisioning | SessionState::Resetting | SessionState::Unknown,
                None,
            ) => {
                self.catalog
                    .remove_game_disk(disk.id, Some("reconciled: nothing left on the backend"))
                    .await?;
                self.emit("game_disk", disk.id, "removed", Some("reconciled".into()));
                return Ok(self.catalog.game_disk(disk.id).await?.unwrap_or(disk));
            }
            (SessionState::Ready, None) => (
                SessionState::Unknown,
                Some(format!("{name} is missing from the pool")),
            ),
        };
        if state == disk.state && detail == disk.detail {
            return Ok(disk);
        }
        tracing::warn!(disk = %disk.id, from = %disk.state, to = %state, detail = ?detail,
            "game disk reconciled");
        let updated = self
            .catalog
            .set_game_disk_state(disk.id, state, detail.as_deref())
            .await?;
        self.emit("game_disk", disk.id, state.as_str(), detail);
        Ok(updated)
    }

    /// Operator recovery of an `unknown` game disk; see
    /// [`StorageService::recover_session`].
    pub async fn recover_game_disk(
        &self,
        id: Uuid,
        adopt: bool,
        actor: &str,
        correlation: &str,
    ) -> OpResult<GameDisk> {
        let disk = self
            .catalog
            .game_disk(id)
            .await?
            .ok_or_else(|| OpError::not_found("game disk"))?;
        let _guard = self.lock(&client_resource(disk.client_id)).await;
        if disk.state != SessionState::Unknown {
            return Err(OpError::state(format!(
                "game disk {id} is {}, not unknown",
                disk.state
            )));
        }
        let result = if adopt {
            let name = disk.volume()?;
            let volume = self
                .storage
                .volume_list()
                .await?
                .into_iter()
                .find(|v| v.name == name)
                .ok_or_else(|| OpError::not_found(&format!("volume {name}")))?;
            self.catalog.set_game_disk_volume(id, &volume.uuid).await?;
            let refreshed = self
                .catalog
                .game_disk(id)
                .await?
                .ok_or_else(|| OpError::not_found("game disk"))?;
            self.reconcile_game_disk(refreshed).await?
        } else {
            self.catalog
                .remove_game_disk(id, Some("forgotten by an operator"))
                .await?;
            self.emit("game_disk", id, "removed", Some("forgotten".into()));
            self.catalog
                .game_disk(id)
                .await?
                .ok_or_else(|| OpError::not_found("game disk"))?
        };
        let _ = self
            .catalog
            .audit(
                actor,
                if adopt {
                    "game_disk.adopt"
                } else {
                    "game_disk.forget"
                },
                &format!("game-disk:{id}"),
                "succeeded",
                correlation,
                None,
                Some(result.state.as_str()),
            )
            .await;
        Ok(result)
    }

    /// Checks that `key` names a game image.
    pub async fn game_image(&self, key: &str) -> OpResult<super::catalog::Image> {
        let image = self
            .catalog
            .image(key)
            .await?
            .ok_or_else(|| OpError::not_found(&format!("image {key:?}")))?;
        if image.kind != ImageKind::Game {
            return Err(OpError::invalid(format!(
                "image {} is a {} image, not a game",
                image.name, image.kind
            )));
        }
        Ok(image)
    }
}
