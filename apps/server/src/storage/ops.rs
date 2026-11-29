//! Job bodies. Each one runs on a worker with the job's resource lock held by
//! the queue (one running job per resource), takes the client lock where it
//! touches a client's session, records intent before every backend call, and
//! cleans up (or leaves the object for recovery) when a step fails.

use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::watch;
use uuid::Uuid;

use diskora_storage::{
    CallOptions, ErrorCode, ImportResult, SourceFormat, VolumeInfo, VolumeName, VolumeRef,
};

use super::catalog::{SessionState, SnapshotState, SourceKind, Version, VersionState};
use super::jobs::Job;
use super::{client_resource, OpError, OpResult, StorageService};
use crate::db::Writeback;

pub const IMAGE_IMPORT: &str = "image.import";
pub const IMAGE_PUBLISH: &str = "image.publish";
pub const IMAGE_RETIRE: &str = "image.retire";
pub const IMAGE_EXPORT: &str = "image.export";
pub const IMAGE_UPDATE: &str = "image.update";
pub const IMAGE_ROLLBACK: &str = "image.rollback";
pub const GAME_RESET: &str = "client.game_reset";
pub const GAME_PROMOTE: &str = "client.game_promote";
pub const CLIENT_RESET: &str = "client.reset";
pub const CLIENT_RESTORE: &str = "client.restore";
pub const CLIENT_PROMOTE: &str = "client.promote";
pub const SNAPSHOT_CREATE: &str = "snapshot.create";
pub const SNAPSHOT_DELETE: &str = "snapshot.delete";
pub const CACHE_ATTACH: &str = "cache.attach";
pub const CACHE_DETACH: &str = "cache.detach";
pub const BACKUP_CREATE: &str = "backup.create";
pub const BACKUP_RESTORE: &str = "backup.restore";
/// Backups and restores run one at a time.
pub const BACKUP_RESOURCE: &str = "backup";

/// Jobs on the thin pool as a whole (cache changes) run one at a time.
pub const POOL_RESOURCE: &str = "pool";

/// Source formats an import accepts. `wim` deploys a Windows image onto a new
/// GPT disk; the others are copied block for block.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ImportFormat {
    Raw,
    Vhd,
    Vhdx,
    Wim,
}

impl ImportFormat {
    fn block(self) -> Option<SourceFormat> {
        match self {
            Self::Raw => Some(SourceFormat::Raw),
            Self::Vhd => Some(SourceFormat::Vhd),
            Self::Vhdx => Some(SourceFormat::Vhdx),
            Self::Wim => None,
        }
    }

    fn kind(self) -> SourceKind {
        match self {
            Self::Raw => SourceKind::Raw,
            Self::Vhd => SourceKind::Vhd,
            Self::Vhdx => SourceKind::Vhdx,
            Self::Wim => SourceKind::Wim,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ImportPayload {
    pub image_id: Uuid,
    pub path: PathBuf,
    pub format: ImportFormat,
    /// WIM only: the image index inside the file (1-based).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wim_index: Option<u32>,
    /// WIM only: the size of the disk to create.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub os_build: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub driver_profile: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VersionPayload {
    pub image_id: Uuid,
    pub version_id: Uuid,
}

/// An incremental update: a new version that is a thin snapshot of
/// `parent_id`, made equal to a RAW source of the same size by writing only
/// the blocks that differ.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UpdatePayload {
    pub image_id: Uuid,
    pub parent_id: Uuid,
    pub path: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GamePayload {
    pub client_id: Uuid,
    pub image_id: Uuid,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExportPayload {
    pub image_id: Uuid,
    pub version_id: Uuid,
    pub path: PathBuf,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClientPayload {
    pub client_id: Uuid,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RestorePayload {
    pub client_id: Uuid,
    pub snapshot_id: Uuid,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PromotePayload {
    pub client_id: Uuid,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SnapshotPayload {
    pub client_id: Uuid,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default)]
    pub keep: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SnapshotDeletePayload {
    pub client_id: Uuid,
    pub snapshot_id: Uuid,
}

fn payload<T: for<'de> Deserialize<'de>>(job: &Job) -> OpResult<T> {
    serde_json::from_value(job.payload.clone())
        .map_err(|e| OpError::invalid(format!("job {} payload: {e}", job.id)))
}

pub(super) async fn run(service: &StorageService, job: &Job) -> OpResult<Value> {
    let ctx = Ctx::new(service, job);
    match job.kind.as_str() {
        IMAGE_IMPORT => import(&ctx, payload(job)?).await,
        IMAGE_PUBLISH => publish(&ctx, payload(job)?, "publish").await,
        IMAGE_ROLLBACK => publish(&ctx, payload(job)?, "rollback").await,
        IMAGE_UPDATE => update(&ctx, payload(job)?).await,
        GAME_RESET => game_reset(&ctx, payload(job)?).await,
        GAME_PROMOTE => game_promote(&ctx, payload(job)?).await,
        IMAGE_RETIRE => retire(&ctx, payload(job)?).await,
        IMAGE_EXPORT => export(&ctx, payload(job)?).await,
        CLIENT_RESET => reset(&ctx, payload(job)?).await,
        CLIENT_RESTORE => restore(&ctx, payload(job)?).await,
        CLIENT_PROMOTE => promote(&ctx, payload(job)?).await,
        SNAPSHOT_CREATE => snapshot_create(&ctx, payload(job)?).await,
        SNAPSHOT_DELETE => snapshot_delete(&ctx, payload(job)?).await,
        CACHE_ATTACH | CACHE_DETACH => cache_change(&ctx, job.kind == CACHE_ATTACH).await,
        BACKUP_CREATE => backup_create(&ctx, payload(job)?).await,
        BACKUP_RESTORE => backup_restore(&ctx, payload(job)?).await,
        other => Err(OpError::invalid(format!("unknown job kind {other:?}"))),
    }
}

/// One job's view of the service: its cancel flag and progress reporting.
struct Ctx<'a> {
    service: &'a StorageService,
    job: &'a Job,
    cancel: Arc<std::sync::atomic::AtomicBool>,
}

impl<'a> Ctx<'a> {
    fn new(service: &'a StorageService, job: &'a Job) -> Self {
        let cancel = service.jobs.cancel_flag(job.id);
        if job.cancel_requested {
            cancel.store(true, Ordering::SeqCst);
        }
        Self {
            service,
            job,
            cancel,
        }
    }

    fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::SeqCst)
    }

    /// Fails with `cancelled` if a cancel was requested. Called between steps.
    fn checkpoint(&self) -> OpResult<()> {
        if self.cancelled() {
            Err(OpError::new("cancelled", "cancelled by an operator"))
        } else {
            Ok(())
        }
    }

    async fn audit(&self, action: &str, resource: &str, outcome: &str, detail: Option<&str>) {
        let _ = self
            .service
            .catalog
            .audit(
                &self.job.actor,
                action,
                resource,
                outcome,
                &self.job.correlation_id,
                Some(self.job.id),
                detail,
            )
            .await;
    }

    /// Runs a long helper call with progress written to the job row (at most
    /// a few times a second) and the job's cancel flag attached.
    async fn long_call<T, F>(&self, call: impl FnOnce(CallOptions) -> F) -> OpResult<T>
    where
        F: std::future::Future<Output = Result<T, diskora_storage::StorageError>>,
    {
        let (tx, mut rx) = watch::channel((0u64, 0u64));
        let options = CallOptions {
            progress: Some(Arc::new(move |done, total| {
                let _ = tx.send((done, total));
            })),
            cancel: Some(self.cancel.clone()),
        };
        let jobs = &self.service.jobs;
        let id = self.job.id;
        let result = {
            let writer = async {
                while rx.changed().await.is_ok() {
                    let (done, total) = *rx.borrow_and_update();
                    let _ = jobs.set_progress(id, done, total).await;
                    tokio::time::sleep(std::time::Duration::from_millis(250)).await;
                }
                // The sender is gone; wait for the call to finish.
                std::future::pending::<()>().await;
            };
            let call = call(options);
            tokio::pin!(call);
            tokio::pin!(writer);
            tokio::select! {
                r = &mut call => r,
                () = &mut writer => unreachable!("the writer never finishes"),
            }
        };
        let (done, total) = *rx.borrow();
        if total > 0 {
            let _ = jobs.set_progress(id, done, total).await;
        }
        result.map_err(OpError::from)
    }
}

// ---- images ----

async fn import(ctx: &Ctx<'_>, p: ImportPayload) -> OpResult<Value> {
    let s = ctx.service;
    let image = s
        .catalog
        .image_by_id(p.image_id)
        .await?
        .ok_or_else(|| OpError::not_found("image"))?;
    let size = match p.format.block() {
        Some(format) => s.storage.source_inspect(p.path.clone(), format).await?,
        None => {
            if p.wim_index.unwrap_or(0) == 0 {
                return Err(OpError::invalid("a WIM import needs wim_index (1 or more)"));
            }
            p.size_bytes
                .ok_or_else(|| OpError::invalid("a WIM import needs size_bytes"))?
        }
    };
    if size == 0 {
        return Err(OpError::invalid("the source is empty"));
    }
    s.admit(size).await?;
    ctx.checkpoint()?;

    let draft = s
        .catalog
        .insert_draft(
            image.id,
            p.format.kind(),
            p.os_build.as_deref(),
            p.driver_profile.as_deref(),
            p.note.as_deref(),
            None,
        )
        .await?;
    let _ = s
        .jobs
        .set_result(
            ctx.job.id,
            &json!({ "version_id": draft.id, "number": draft.number }),
        )
        .await;
    let resource = format!("version:{}", draft.id);
    ctx.audit("version.import", &resource, "requested", None)
        .await;
    s.emit("version", draft.id, "draft", None);

    if let Err(err) = stage(ctx, &draft, &p, size).await {
        abandon_draft(ctx, &draft, &err).await;
        ctx.audit(
            "version.import",
            &resource,
            "failed",
            Some(&err.to_string()),
        )
        .await;
        return Err(err);
    }
    let version = s
        .catalog
        .version(draft.id)
        .await?
        .ok_or_else(|| OpError::not_found("version"))?;
    ctx.audit("version.import", &resource, "succeeded", None)
        .await;
    s.emit("version", version.id, "validated", None);
    tracing::info!(image = %image.name, version = version.number, blake3 = ?version.blake3,
        "image version validated");
    Ok(json!({
        "image_id": image.id,
        "version_id": version.id,
        "number": version.number,
        "virtual_size": version.virtual_size,
        "partition_layout": version.partition_layout,
        "blake3": version.blake3,
    }))
}

/// Creates the draft's volume, writes the source, protects it, reads the
/// digest back and marks the version validated.
async fn stage(ctx: &Ctx<'_>, draft: &Version, p: &ImportPayload, size: u64) -> OpResult<()> {
    let s = ctx.service;
    let name = draft.volume()?;
    let info = s.storage.volume_create(&name, size).await?;
    s.catalog.set_version_volume(draft.id, &info.uuid).await?;
    let volume = info.reference();
    ctx.checkpoint()?;

    let imported: ImportResult = match p.format.block() {
        Some(format) => {
            ctx.long_call(|o| s.storage.volume_import(&volume, p.path.clone(), format, o))
                .await?
        }
        None => {
            let index = p.wim_index.unwrap_or(1);
            ctx.long_call(|o| s.storage.wim_deploy(&volume, p.path.clone(), index, o))
                .await?
        }
    };
    ctx.checkpoint()?;
    s.storage.volume_protect(&volume).await?;
    // Read the protected base back once more: what is validated is what is on
    // storage now, not what the import step saw.
    let digest = ctx
        .long_call(|o| s.storage.volume_digest(&volume, imported.virtual_size, o))
        .await?;
    if digest != imported.blake3 {
        return Err(OpError::new(
            "digest_mismatch",
            format!(
                "the base reads back as {digest}, but the import wrote {}",
                imported.blake3
            ),
        ));
    }
    let boot_files = (p.format == ImportFormat::Wim).then_some("bcd-required");
    s.catalog
        .validate_version(
            draft.id,
            imported.virtual_size,
            imported.layout.as_str(),
            &imported.blake3,
            boot_files,
        )
        .await?;
    Ok(())
}

/// A failed or cancelled import: remove the draft's volume if it is provably
/// ours, then retire the draft. The image's published pointer is never
/// touched by an import.
async fn abandon_draft(ctx: &Ctx<'_>, draft: &Version, why: &OpError) {
    let s = ctx.service;
    let reason = format!("import failed: {why}");
    let current = match s.catalog.version(draft.id).await {
        Ok(Some(v)) => v,
        _ => return,
    };
    let mut volume_left = false;
    match current.volume_ref() {
        Ok(Some(volume)) => match s.storage.volume_remove(&volume).await {
            Ok(()) => {}
            Err(err) if err.is(ErrorCode::NotFound) => {}
            Err(err) => {
                tracing::warn!(version = %draft.id, error = %err,
                    "cannot remove the failed import's volume; it is left for recovery");
                volume_left = true;
            }
        },
        Ok(None) => {
            // The create may have happened without its UUID reaching the
            // catalog. Anything with the name is listed as an orphan.
        }
        Err(_) => volume_left = true,
    }
    if let Ok(Some(_)) = s.catalog.retire(draft.id, &reason).await {
        if !volume_left {
            let _ = s.catalog.clear_version_volume(draft.id).await;
        }
    }
    s.emit("version", draft.id, "retired", Some(why.code.to_owned()));
}

async fn image_version(s: &StorageService, image_id: Uuid, version_id: Uuid) -> OpResult<Version> {
    let version = s
        .catalog
        .version(version_id)
        .await?
        .filter(|v| v.image_id == image_id)
        .ok_or_else(|| OpError::not_found("version"))?;
    Ok(version)
}

fn verified_ref(version: &Version) -> OpResult<(VolumeRef, u64, String)> {
    let volume = version
        .volume_ref()?
        .ok_or_else(|| OpError::state("the version's volume identity is not recorded"))?;
    let size = version
        .virtual_size
        .ok_or_else(|| OpError::state("the version has no recorded size"))?;
    let blake3 = version
        .blake3
        .clone()
        .ok_or_else(|| OpError::state("the version has no recorded digest"))?;
    Ok((volume, size, blake3))
}

async fn update(ctx: &Ctx<'_>, p: UpdatePayload) -> OpResult<Value> {
    let s = ctx.service;
    let image = s
        .catalog
        .image_by_id(p.image_id)
        .await?
        .ok_or_else(|| OpError::not_found("image"))?;
    let parent = image_version(s, image.id, p.parent_id).await?;
    if !parent.bootable() {
        return Err(OpError::state(format!(
            "version {} is {}; updates start from a validated or published version",
            parent.number, parent.state
        )));
    }
    let (source, size, _) = verified_ref(&parent)?;
    let source_size = s
        .storage
        .source_inspect(p.path.clone(), SourceFormat::Raw)
        .await?;
    if source_size != size {
        return Err(OpError::invalid(format!(
            "an update keeps the disk's size: the source is {source_size} bytes, version {} \
             is {size}; import a new version instead",
            parent.number
        )));
    }
    s.admit(0).await?;
    ctx.checkpoint()?;
    let draft = s
        .catalog
        .insert_draft(
            image.id,
            SourceKind::Raw,
            parent.os_build.as_deref(),
            parent.driver_profile.as_deref(),
            p.note.as_deref(),
            Some(parent.id),
        )
        .await?;
    let _ = s
        .jobs
        .set_result(
            ctx.job.id,
            &json!({ "version_id": draft.id, "number": draft.number }),
        )
        .await;
    let resource = format!("version:{}", draft.id);
    ctx.audit(
        "version.update",
        &resource,
        "requested",
        Some(&format!("from version {}", parent.number)),
    )
    .await;
    s.emit("version", draft.id, "draft", Some("update".into()));
    let staged = async {
        let info = s.storage.volume_snapshot(&source, &draft.volume()?).await?;
        s.catalog.set_version_volume(draft.id, &info.uuid).await?;
        let volume = info.reference();
        ctx.checkpoint()?;
        let synced = ctx
            .long_call(|o| s.storage.volume_sync(&volume, p.path.clone(), o))
            .await?;
        ctx.checkpoint()?;
        s.storage.volume_protect(&volume).await?;
        let digest = ctx
            .long_call(|o| s.storage.volume_digest(&volume, synced.virtual_size, o))
            .await?;
        if digest != synced.blake3 {
            return Err(OpError::new(
                "digest_mismatch",
                format!(
                    "the update reads back as {digest}, but the source is {}",
                    synced.blake3
                ),
            ));
        }
        s.catalog
            .validate_version(
                draft.id,
                synced.virtual_size,
                synced.layout.as_str(),
                &synced.blake3,
                parent.boot_files.as_deref(),
            )
            .await?;
        OpResult::Ok(synced)
    }
    .await;
    let synced = match staged {
        Ok(synced) => synced,
        Err(err) => {
            abandon_draft(ctx, &draft, &err).await;
            ctx.audit(
                "version.update",
                &resource,
                "failed",
                Some(&err.to_string()),
            )
            .await;
            return Err(err);
        }
    };
    ctx.audit(
        "version.update",
        &resource,
        "succeeded",
        Some(&format!("{} bytes written", synced.written_bytes)),
    )
    .await;
    s.emit("version", draft.id, "validated", Some("update".into()));
    tracing::info!(image = %image.name, version = draft.number, parent = parent.number,
        written = synced.written_bytes, "incremental update validated");
    Ok(json!({
        "image_id": image.id,
        "version_id": draft.id,
        "number": draft.number,
        "parent_version_id": parent.id,
        "parent_number": parent.number,
        "virtual_size": synced.virtual_size,
        "blake3": synced.blake3,
        "compared_bytes": synced.compared_bytes,
        "written_bytes": synced.written_bytes,
    }))
}

async fn publish(ctx: &Ctx<'_>, p: VersionPayload, action: &str) -> OpResult<Value> {
    let s = ctx.service;
    let image = s
        .catalog
        .image_by_id(p.image_id)
        .await?
        .ok_or_else(|| OpError::not_found("image"))?;
    let version = image_version(s, image.id, p.version_id).await?;
    if !version.bootable() {
        return Err(OpError::state(format!(
            "version {} is {}; only a validated version can be published",
            version.number, version.state
        )));
    }
    let (volume, size, expected) = verified_ref(&version)?;
    // The pointer moves only after the base is read back and matches.
    let digest = ctx
        .long_call(|o| s.storage.volume_digest(&volume, size, o))
        .await?;
    if digest != expected {
        return Err(OpError::new(
            "digest_mismatch",
            format!(
                "version {} reads back as {digest}, recorded {expected}; not published",
                version.number
            ),
        ));
    }
    ctx.checkpoint()?;
    // The pointer as it is now, not as it was when the job was queued.
    let image = s
        .catalog
        .image_by_id(image.id)
        .await?
        .ok_or_else(|| OpError::not_found("image"))?;
    if !s
        .catalog
        .publish(
            image.id,
            version.id,
            action,
            &ctx.job.actor,
            Some(ctx.job.id),
        )
        .await?
    {
        return Err(OpError::state(format!(
            "version {} stopped being publishable",
            version.number
        )));
    }
    ctx.audit(
        &format!("image.{action}"),
        &format!("image:{}", image.id),
        "succeeded",
        Some(&format!("version {}", version.number)),
    )
    .await;
    s.emit("image", image.id, "published", Some(version.id.to_string()));
    tracing::info!(image = %image.name, version = version.number, action, "image version published");
    Ok(json!({
        "image_id": image.id,
        "version_id": version.id,
        "number": version.number,
        "previous_version_id": image.published_version_id,
    }))
}

async fn retire(ctx: &Ctx<'_>, p: VersionPayload) -> OpResult<Value> {
    let s = ctx.service;
    let version = image_version(s, p.image_id, p.version_id).await?;
    let version = if version.state == VersionState::Retired {
        version
    } else {
        match s
            .catalog
            .retire(version.id, "retired by an operator")
            .await?
        {
            Some(v) => v,
            None => {
                let refs = s.catalog.version_references(version.id).await?;
                return Err(OpError::new(
                    "version_in_use",
                    refs.describe(version.number),
                ));
            }
        }
    };
    if let Some(volume) = version.volume_ref()? {
        match s.storage.volume_remove(&volume).await {
            Ok(()) => {}
            Err(err) if err.is(ErrorCode::NotFound) => {}
            Err(err) => {
                return Err(OpError::from(err));
            }
        }
        s.catalog.clear_version_volume(version.id).await?;
    }
    ctx.audit(
        "version.retire",
        &format!("version:{}", version.id),
        "succeeded",
        None,
    )
    .await;
    s.emit("version", version.id, "retired", None);
    Ok(json!({ "version_id": version.id, "number": version.number }))
}

async fn export(ctx: &Ctx<'_>, p: ExportPayload) -> OpResult<Value> {
    let s = ctx.service;
    let version = image_version(s, p.image_id, p.version_id).await?;
    if version.state == VersionState::Draft || version.state == VersionState::Retired {
        return Err(OpError::state(format!(
            "version {} is {}; only validated or published versions export",
            version.number, version.state
        )));
    }
    let (volume, size, expected) = verified_ref(&version)?;
    let digest = ctx
        .long_call(|o| s.storage.volume_export(&volume, size, p.path.clone(), o))
        .await?;
    if digest != expected {
        return Err(OpError::new(
            "digest_mismatch",
            format!(
                "the export of version {} hashed to {digest}, recorded {expected}; \
                 discard {}",
                version.number,
                p.path.display()
            ),
        ));
    }
    Ok(json!({
        "version_id": version.id,
        "path": p.path,
        "bytes": size,
        "blake3": digest,
        "format": "raw",
    }))
}

// ---- clients ----

/// Discards the client's private volume and then its game disks: the system
/// session's verified detach takes every LUN of the export with it.
async fn reset(ctx: &Ctx<'_>, p: ClientPayload) -> OpResult<Value> {
    let s = ctx.service;
    let _guard = s.lock(&client_resource(p.client_id)).await;
    let Some(session) = s.catalog.live_session(p.client_id).await? else {
        let games = s
            .discard_client_games(p.client_id, &ctx.job.actor, "reset by an operator")
            .await?;
        return Ok(json!({
            "client_id": p.client_id,
            "reset": !games.is_empty(),
            "game_disks": games,
        }));
    };
    let session = if session.state == SessionState::Ready {
        session
    } else {
        s.reconcile_session(session).await?
    };
    match session.state {
        SessionState::Removed => {
            return Ok(json!({ "client_id": p.client_id, "reset": false }));
        }
        SessionState::Unknown => {
            return Err(OpError::new(
                "session_unknown",
                format!(
                    "session {} needs recovery first: {}",
                    session.id,
                    session.detail.as_deref().unwrap_or("backend state unknown")
                ),
            ))
        }
        _ => {}
    }
    s.discard(&session, &ctx.job.actor, "reset by an operator")
        .await?;
    let games = s
        .discard_client_games(p.client_id, &ctx.job.actor, "reset by an operator")
        .await?;
    Ok(json!({
        "client_id": p.client_id,
        "session_id": session.id,
        "reset": true,
        "game_disks": games,
    }))
}

/// Discards one game disk after taking it out of the client's export, which
/// needs the client logged out. The next boot creates a fresh one.
async fn game_reset(ctx: &Ctx<'_>, p: GamePayload) -> OpResult<Value> {
    let s = ctx.service;
    let _guard = s.lock(&client_resource(p.client_id)).await;
    let Some(disk) = s
        .catalog
        .live_game_disks(p.client_id)
        .await?
        .into_iter()
        .find(|d| d.image_id == p.image_id)
    else {
        return Ok(json!({ "client_id": p.client_id, "image_id": p.image_id, "reset": false }));
    };
    let disk = if disk.state == SessionState::Ready {
        disk
    } else {
        s.reconcile_game_disk(disk).await?
    };
    match disk.state {
        SessionState::Removed => {
            return Ok(json!({ "client_id": p.client_id, "image_id": p.image_id, "reset": false }))
        }
        SessionState::Unknown => {
            return Err(OpError::new(
                "session_unknown",
                format!("game disk {} needs recovery first", disk.id),
            ))
        }
        _ => {}
    }
    s.unexport_game(p.client_id, disk.id).await?;
    s.discard_game_disk(&disk, &ctx.job.actor, "reset by an operator")
        .await?;
    Ok(json!({
        "client_id": p.client_id,
        "image_id": p.image_id,
        "game_disk_id": disk.id,
        "reset": true,
    }))
}

/// Turns a detached maintenance game disk into a new validated version of the
/// game: the updater's output, staged for publication.
async fn game_promote(ctx: &Ctx<'_>, p: GamePayload) -> OpResult<Value> {
    let s = ctx.service;
    let _guard = s.lock(&client_resource(p.client_id)).await;
    let disk = s
        .catalog
        .live_game_disks(p.client_id)
        .await?
        .into_iter()
        .find(|d| d.image_id == p.image_id)
        .ok_or_else(|| OpError::state("the client has no live disk of this game"))?;
    if disk.writeback != Writeback::Maintenance {
        return Err(OpError::state(format!(
            "game disk {} is {}; only a maintenance game disk can be promoted",
            disk.id, disk.writeback
        )));
    }
    if disk.state != SessionState::Ready {
        return Err(OpError::state(format!(
            "game disk {} is {}",
            disk.id, disk.state
        )));
    }
    let source = disk
        .volume_ref()?
        .ok_or_else(|| OpError::state("game disk volume identity is not recorded"))?;
    let parent = s
        .catalog
        .version(disk.version_id)
        .await?
        .ok_or_else(|| OpError::not_found("game version"))?;
    // Verified detach of this LUN first: nobody may write while the clone is taken.
    s.unexport_game(p.client_id, disk.id).await?;
    let draft = promote_volume(ctx, &source, &parent, p.note.as_deref()).await?;
    s.discard_game_disk(&disk, &ctx.job.actor, "promoted to a new game version")
        .await?;
    Ok(json!({
        "client_id": p.client_id,
        "game_disk_id": disk.id,
        "version_id": draft.id,
        "number": draft.number,
        "parent_version_id": parent.id,
    }))
}

async fn restore(ctx: &Ctx<'_>, p: RestorePayload) -> OpResult<Value> {
    let s = ctx.service;
    let _guard = s.lock(&client_resource(p.client_id)).await;
    let client = s
        .clients
        .get(p.client_id)
        .await?
        .ok_or_else(|| OpError::not_found("client"))?;
    let Some(crate::db::Assignment::SystemDisk { writeback, .. }) = client.assignment() else {
        return Err(OpError::state("the client is not assigned system-disk"));
    };
    let snap = s
        .catalog
        .snapshot(p.snapshot_id)
        .await?
        .filter(|sn| sn.client_id == client.id)
        .ok_or_else(|| OpError::not_found("snapshot"))?;
    if snap.state != SnapshotState::Ready {
        return Err(OpError::state(format!(
            "snapshot {} is {}",
            snap.id, snap.state
        )));
    }
    if let Some(session) = s.catalog.live_session(client.id).await? {
        if session.state == SessionState::Unknown {
            return Err(OpError::new(
                "session_unknown",
                format!("session {} needs recovery first", session.id),
            ));
        }
        s.discard(&session, &ctx.job.actor, "replaced by a snapshot restore")
            .await?;
    }
    ctx.checkpoint()?;
    let session = s
        .provision(
            &client,
            snap.version_id,
            writeback,
            Some(&snap),
            Some(&ctx.job.actor),
        )
        .await?;
    Ok(json!({
        "client_id": client.id,
        "snapshot_id": snap.id,
        "session_id": session.id,
        "version_id": session.version_id,
    }))
}

async fn promote(ctx: &Ctx<'_>, p: PromotePayload) -> OpResult<Value> {
    let s = ctx.service;
    let _guard = s.lock(&client_resource(p.client_id)).await;
    let session = s
        .catalog
        .live_session(p.client_id)
        .await?
        .ok_or_else(|| OpError::state("the client has no live session"))?;
    if session.writeback != Writeback::Maintenance {
        return Err(OpError::state(format!(
            "session {} is {}; only a maintenance session can be promoted",
            session.id, session.writeback
        )));
    }
    if session.state != SessionState::Ready {
        return Err(OpError::state(format!(
            "session {} is {}",
            session.id, session.state
        )));
    }
    let source = session
        .volume_ref()?
        .ok_or_else(|| OpError::state("session volume identity is not recorded"))?;
    let parent = s
        .catalog
        .version(session.version_id)
        .await?
        .ok_or_else(|| OpError::not_found("session version"))?;
    // Verified detach first: no client may write while the clone is taken.
    match s.storage.target_remove(&session.target()?).await {
        Ok(()) => {}
        Err(err) if err.is(ErrorCode::NotFound) => {}
        Err(err) if err.is(ErrorCode::Busy) => {
            return Err(OpError::new(
                "session_attached",
                format!(
                    "the client is still logged in to session {}; shut it down first",
                    session.id
                ),
            ))
        }
        Err(err) => return Err(err.into()),
    }
    let draft = promote_volume(ctx, &source, &parent, p.note.as_deref()).await?;
    // The maintenance clone is now the new version's base; the session's own
    // volume is no longer needed.
    s.discard(&session, &ctx.job.actor, "promoted to a new image version")
        .await?;
    Ok(json!({
        "client_id": p.client_id,
        "session_id": session.id,
        "version_id": draft.id,
        "number": draft.number,
        "parent_version_id": parent.id,
    }))
}

/// Clones a detached writable volume into a new validated version of
/// `parent`'s image: snapshot, protect, read back, validate.
async fn promote_volume(
    ctx: &Ctx<'_>,
    source: &VolumeRef,
    parent: &Version,
    note: Option<&str>,
) -> OpResult<Version> {
    let s = ctx.service;
    s.admit(0).await?;
    let size = parent
        .virtual_size
        .ok_or_else(|| OpError::state("the parent version has no recorded size"))?;
    let draft = s
        .catalog
        .insert_draft(
            parent.image_id,
            SourceKind::Maintenance,
            parent.os_build.as_deref(),
            parent.driver_profile.as_deref(),
            note,
            Some(parent.id),
        )
        .await?;
    let _ = s
        .jobs
        .set_result(
            ctx.job.id,
            &json!({ "version_id": draft.id, "number": draft.number }),
        )
        .await;
    let staged = async {
        let info = s.storage.volume_snapshot(source, &draft.volume()?).await?;
        s.catalog.set_version_volume(draft.id, &info.uuid).await?;
        let volume = info.reference();
        s.storage.volume_protect(&volume).await?;
        let digest = ctx
            .long_call(|o| s.storage.volume_digest(&volume, size, o))
            .await?;
        let layout = parent.partition_layout.as_deref().unwrap_or("none");
        s.catalog
            .validate_version(
                draft.id,
                size,
                layout,
                &digest,
                parent.boot_files.as_deref(),
            )
            .await
            .map_err(OpError::from)
    }
    .await;
    match staged {
        Ok(version) => {
            s.emit("version", draft.id, "validated", Some("promoted".into()));
            Ok(version)
        }
        Err(err) => {
            abandon_draft(ctx, &draft, &err).await;
            Err(err)
        }
    }
}

// ---- snapshots ----

async fn snapshot_create(ctx: &Ctx<'_>, p: SnapshotPayload) -> OpResult<Value> {
    let s = ctx.service;
    let _guard = s.lock(&client_resource(p.client_id)).await;
    let session = s
        .catalog
        .live_session(p.client_id)
        .await?
        .ok_or_else(|| OpError::state("the client has no live session to snapshot"))?;
    if session.state != SessionState::Ready {
        return Err(OpError::state(format!(
            "session {} is {}",
            session.id, session.state
        )));
    }
    let source = session
        .volume_ref()?
        .ok_or_else(|| OpError::state("session volume identity is not recorded"))?;
    s.admit(0).await?;
    let id = Uuid::new_v4();
    let snap = s
        .catalog
        .insert_snapshot(id, &session, p.label.as_deref(), p.keep)
        .await?;
    let made = async {
        let info = s.storage.volume_snapshot(&source, &snap.volume()?).await?;
        s.catalog
            .set_snapshot(id, SnapshotState::Creating, Some(&info.uuid))
            .await?;
        s.storage.volume_protect(&info.reference()).await?;
        s.catalog
            .set_snapshot(id, SnapshotState::Ready, None)
            .await?;
        OpResult::Ok(())
    }
    .await;
    if let Err(err) = made {
        let volumes = s.storage.volume_list().await.unwrap_or_default();
        if let Ok(Some(current)) = s.catalog.snapshot(id).await {
            let _ = s.reconcile_snapshot(current, &volumes).await;
        }
        return Err(err);
    }
    s.emit("snapshot", id, "ready", None);
    let pruned = prune(ctx, p.client_id).await?;
    Ok(json!({
        "client_id": p.client_id,
        "snapshot_id": id,
        "session_id": session.id,
        "consistency": "crash-consistent",
        "pruned": pruned,
    }))
}

/// Deletes the oldest unkept snapshots beyond the retention count. The caller
/// holds the client lock.
async fn prune(ctx: &Ctx<'_>, client_id: Uuid) -> OpResult<Vec<Uuid>> {
    let s = ctx.service;
    let retention = usize::try_from(s.config.snapshot_retention).unwrap_or(usize::MAX);
    let candidates: Vec<_> = s
        .catalog
        .snapshots(client_id)
        .await?
        .into_iter()
        .filter(|sn| !sn.keep && sn.state == SnapshotState::Ready)
        .collect();
    let excess = candidates.len().saturating_sub(retention);
    let mut pruned = Vec::new();
    for snap in candidates.into_iter().take(excess) {
        match delete_snapshot(s, &snap).await {
            Ok(()) => pruned.push(snap.id),
            Err(err) => {
                tracing::warn!(snapshot = %snap.id, error = %err, "retention could not delete a snapshot");
            }
        }
    }
    Ok(pruned)
}

async fn delete_snapshot(s: &StorageService, snap: &super::catalog::Snapshot) -> OpResult<()> {
    s.catalog
        .set_snapshot(snap.id, SnapshotState::Deleting, None)
        .await?;
    match snap.volume_ref()? {
        Some(volume) => match s.storage.volume_remove(&volume).await {
            Ok(()) => {}
            Err(err) if err.is(ErrorCode::NotFound) => {}
            Err(err) => {
                let volumes = s.storage.volume_list().await.unwrap_or_default();
                if let Ok(Some(current)) = s.catalog.snapshot(snap.id).await {
                    let _ = s.reconcile_snapshot(current, &volumes).await;
                }
                return Err(err.into());
            }
        },
        None => {
            let volumes = s.storage.volume_list().await?;
            let current = s
                .catalog
                .snapshot(snap.id)
                .await?
                .ok_or_else(|| OpError::not_found("snapshot"))?;
            s.reconcile_snapshot(current, &volumes).await?;
            return Ok(());
        }
    }
    s.catalog
        .set_snapshot(snap.id, SnapshotState::Deleted, None)
        .await?;
    s.emit("snapshot", snap.id, "deleted", None);
    Ok(())
}

async fn snapshot_delete(ctx: &Ctx<'_>, p: SnapshotDeletePayload) -> OpResult<Value> {
    let s = ctx.service;
    let _guard = s.lock(&client_resource(p.client_id)).await;
    let snap = s
        .catalog
        .snapshot(p.snapshot_id)
        .await?
        .filter(|sn| sn.client_id == p.client_id)
        .ok_or_else(|| OpError::not_found("snapshot"))?;
    if snap.state == SnapshotState::Deleted {
        return Ok(json!({ "snapshot_id": snap.id, "deleted": false }));
    }
    delete_snapshot(s, &snap).await?;
    Ok(json!({ "snapshot_id": snap.id, "deleted": true }))
}

// ---- cache ----

async fn cache_change(ctx: &Ctx<'_>, attach: bool) -> OpResult<Value> {
    let s = ctx.service;
    let status = if attach {
        s.storage.cache_attach().await?
    } else {
        s.storage.cache_detach().await?
    };
    if attach && status.mode.as_deref() != Some("writethrough") {
        return Err(OpError::new(
            "backend_failed",
            format!("the cache reports mode {:?}, not writethrough", status.mode),
        ));
    }
    let action = if attach {
        "cache.attach"
    } else {
        "cache.detach"
    };
    ctx.audit(
        action,
        POOL_RESOURCE,
        "succeeded",
        status.cache_volume.as_deref(),
    )
    .await;
    s.emit(
        "cache",
        Uuid::nil(),
        if status.attached {
            "attached"
        } else {
            "detached"
        },
        status.mode.clone(),
    );
    tracing::info!(attached = status.attached, mode = ?status.mode, "read cache changed");
    Ok(json!(status))
}

// ---- reconciliation ----

/// Retires drafts when no job is running, removing their
/// volumes when the catalog proves they are Diskora's.
pub(super) async fn retire_orphan_drafts(
    s: &StorageService,
    volumes: &[VolumeInfo],
) -> OpResult<usize> {
    let mut retired = 0;
    // Imports and promotions both build drafts; while any job runs, a draft
    // may be one of them.
    if s.jobs.running_count().await? > 0 {
        return Ok(0);
    }
    for image in s.catalog.images().await? {
        for draft in s
            .catalog
            .versions(image.id)
            .await?
            .into_iter()
            .filter(|v| v.state == VersionState::Draft)
        {
            let name: VolumeName = draft.volume()?;
            let present = volumes.iter().find(|v| v.name == name);
            let removable = match (present, &draft.volume_uuid) {
                (None, _) => true,
                (Some(v), Some(uuid)) if &v.uuid == uuid => {
                    match s.storage.volume_remove(&v.reference()).await {
                        Ok(()) => true,
                        Err(err) if err.is(ErrorCode::NotFound) => true,
                        Err(err) => {
                            tracing::warn!(version = %draft.id, error = %err, "orphan draft volume kept");
                            false
                        }
                    }
                }
                // A volume with the draft's name but no recorded (or a
                // different) UUID: leave it for an operator.
                _ => false,
            };
            if s.catalog
                .retire(draft.id, "interrupted import (reconciled)")
                .await?
                .is_some()
            {
                if removable {
                    s.catalog.clear_version_volume(draft.id).await?;
                }
                s.emit("version", draft.id, "retired", Some("reconciled".into()));
                retired += 1;
            }
        }
        // Retired versions whose volume removal did not finish (the helper
        // went away mid-cleanup). Retired means unreferenced, so a volume
        // that is provably theirs can go.
        for version in s
            .catalog
            .versions(image.id)
            .await?
            .into_iter()
            .filter(|v| v.state == VersionState::Retired)
        {
            let Some(volume) = version.volume_ref()? else {
                continue;
            };
            let present = volumes.iter().find(|v| v.name == volume.name);
            let gone = match present {
                None => true,
                Some(v) if v.uuid == volume.uuid => match s.storage.volume_remove(&volume).await {
                    Ok(()) => true,
                    Err(err) if err.is(ErrorCode::NotFound) => true,
                    Err(err) => {
                        tracing::warn!(version = %version.id, error = %err,
                            "retired version's volume kept; retrying at the next reconcile");
                        false
                    }
                },
                // Same name, different UUID: not ours to remove.
                Some(_) => false,
            };
            if gone {
                s.catalog.clear_version_volume(version.id).await?;
            }
        }
    }
    Ok(retired)
}

// ---- backup and restore ----

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BackupPayload {
    pub dir: PathBuf,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BackupRestorePayload {
    pub manifest: PathBuf,
}

/// A backup set: catalog first (`VACUUM INTO`, consistent at one instant),
/// then every validated or published version, exported and checked against
/// its digest, then the manifest. A set without a manifest is incomplete.
async fn backup_create(ctx: &Ctx<'_>, p: BackupPayload) -> OpResult<Value> {
    use super::backup::{sha256_file, write_atomic, Manifest, ManifestVersion, MANIFEST_FORMAT};
    let s = ctx.service;
    let pool = s.catalog.pool();
    let id = Uuid::new_v4();
    let (stamp, created_at): (String, String) = sqlx::query_as(
        "SELECT strftime('%Y%m%dT%H%M%SZ', 'now'), strftime('%Y-%m-%dT%H:%M:%fZ', 'now')",
    )
    .fetch_one(pool)
    .await
    .map_err(crate::db::StoreError::from)?;
    let prefix = format!("diskora-{stamp}-{}", &id.simple().to_string()[..8]);
    let catalog_name = format!("{prefix}.catalog.db");
    let catalog_path = p.dir.join(&catalog_name);
    sqlx::query("VACUUM INTO ?1")
        .bind(catalog_path.to_string_lossy().into_owned())
        .execute(pool)
        .await
        .map_err(|e| OpError::new("backup_failed", format!("cannot copy the catalog: {e}")))?;
    let catalog_sha256 = {
        let path = catalog_path.clone();
        tokio::task::spawn_blocking(move || sha256_file(&path))
            .await
            .map_err(|e| OpError::new("backup_failed", e.to_string()))?
            .map_err(|e| OpError::new("backup_failed", e.to_string()))?
    };
    ctx.checkpoint()?;

    let mut versions = Vec::new();
    for image in s.catalog.images().await? {
        for v in s.catalog.versions(image.id).await? {
            if !matches!(v.state, VersionState::Validated | VersionState::Published) {
                continue;
            }
            ctx.checkpoint()?;
            let (volume, size, expected) = verified_ref(&v)?;
            let file = format!("{prefix}.{}.raw", v.id);
            let path = p.dir.join(&file);
            let digest = ctx
                .long_call(|o| s.storage.volume_export(&volume, size, path.clone(), o))
                .await?;
            if digest != expected {
                return Err(OpError::new(
                    "digest_mismatch",
                    format!(
                        "{} v{} exported as {digest}, recorded {expected}",
                        image.name, v.number
                    ),
                ));
            }
            versions.push(ManifestVersion {
                id: v.id,
                image_id: image.id,
                image_name: image.name.clone(),
                number: v.number,
                state: v.state.as_str().to_owned(),
                size,
                blake3: digest,
                file,
            });
        }
    }
    let bytes: u64 = versions.iter().map(|v| v.size).sum();
    let manifest = Manifest {
        format: MANIFEST_FORMAT,
        diskora_version: env!("CARGO_PKG_VERSION").to_owned(),
        backup_id: id,
        created_at,
        prefix: prefix.clone(),
        catalog_file: catalog_name,
        catalog_sha256: catalog_sha256.clone(),
        versions,
    };
    let manifest_path = p.dir.join(format!("{prefix}.manifest.json"));
    let text = serde_json::to_vec_pretty(&manifest).expect("manifest serializes");
    write_atomic(&manifest_path, &text)
        .map_err(|e| OpError::new("backup_failed", e.to_string()))?;
    sqlx::query(
        "INSERT INTO backups (id, job_id, dir, prefix, catalog_sha256, versions, bytes) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
    )
    .bind(id.to_string())
    .bind(ctx.job.id.to_string())
    .bind(p.dir.to_string_lossy().into_owned())
    .bind(&prefix)
    .bind(&catalog_sha256)
    .bind(manifest.versions.len() as i64)
    .bind(bytes as i64)
    .execute(pool)
    .await
    .map_err(crate::db::StoreError::from)?;
    ctx.audit(
        "backup.create",
        &format!("backup:{id}"),
        "succeeded",
        Some(&format!(
            "{} versions, {bytes} bytes",
            manifest.versions.len()
        )),
    )
    .await;
    s.emit("backup", id, "created", Some(prefix.clone()));
    Ok(json!({
        "backup_id": id,
        "prefix": prefix,
        "manifest": manifest_path,
        "versions": manifest.versions.len(),
        "bytes": bytes,
    }))
}

/// Re-imports every version of a restored backup set, one fresh volume
/// each, and checks it against the manifest's digest. A version whose
/// volume already exists under its recorded identity, with the right
/// digest, is left alone, so the job can run again after an interruption.
async fn backup_restore(ctx: &Ctx<'_>, p: BackupRestorePayload) -> OpResult<Value> {
    use super::backup::Manifest;
    let s = ctx.service;
    let manifest =
        Manifest::load(&p.manifest).map_err(|e| OpError::new("restore_failed", e.to_string()))?;
    let dir = p
        .manifest
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_default();
    let existing = s.storage.volume_list().await?;
    let mut restored = 0usize;
    let mut kept = 0usize;
    for mv in &manifest.versions {
        ctx.checkpoint()?;
        let version = s
            .catalog
            .version(mv.id)
            .await?
            .ok_or_else(|| OpError::not_found("version"))?;
        let name = version.volume()?;
        if let Some(found) = existing.iter().find(|v| v.name == name) {
            if version.volume_uuid.as_deref() == Some(found.uuid.as_str()) {
                let found_ref = found.reference();
                let digest = ctx
                    .long_call(|o| s.storage.volume_digest(&found_ref, mv.size, o))
                    .await?;
                if digest == mv.blake3 {
                    kept += 1;
                    continue;
                }
            }
            return Err(OpError::new(
                "restore_conflict",
                format!(
                    "{} v{}: a volume named {name} already exists and is not this version; \
                     inspect it before restoring",
                    mv.image_name, mv.number
                ),
            ));
        }
        s.admit(mv.size).await?;
        let info = s.storage.volume_create(&name, mv.size).await?;
        s.catalog.set_version_volume(version.id, &info.uuid).await?;
        let volume = info.reference();
        let imported = ctx
            .long_call(|o| {
                s.storage
                    .volume_import(&volume, dir.join(&mv.file), SourceFormat::Raw, o)
            })
            .await?;
        s.storage.volume_protect(&volume).await?;
        let digest = ctx
            .long_call(|o| s.storage.volume_digest(&volume, mv.size, o))
            .await?;
        if digest != mv.blake3 || imported.blake3 != mv.blake3 {
            return Err(OpError::new(
                "digest_mismatch",
                format!(
                    "{} v{} restored as {digest}, the backup recorded {}",
                    mv.image_name, mv.number, mv.blake3
                ),
            ));
        }
        s.emit(
            "version",
            version.id,
            "restored",
            Some(mv.image_name.clone()),
        );
        restored += 1;
    }
    ctx.audit(
        "backup.restore",
        &format!("backup:{}", manifest.backup_id),
        "succeeded",
        Some(&format!(
            "{restored} versions restored, {kept} already present"
        )),
    )
    .await;
    Ok(json!({
        "backup_id": manifest.backup_id,
        "restored": restored,
        "already_present": kept,
    }))
}
