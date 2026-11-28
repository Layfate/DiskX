//! System-disk storage: images, private client volumes, snapshots and jobs,
//! carried out through the restricted `diskora-helper`.
//!
//! The catalog records intent first: every backend object's name is chosen
//! and stored before the helper is asked to create it, and its LVM UUID is
//! stored as soon as the helper reports it. When the outcome of a backend
//! call is not known (a crash, a lost connection), [`StorageService::reconcile_session`]
//! compares the catalog with what the helper actually lists, and anything it
//! cannot prove is Diskora's is left in place and marked `unknown`.

pub mod api;
pub mod bootstorm;
pub mod catalog;
pub mod games;
pub mod jobs;
mod ops;

use std::collections::HashMap;
use std::net::SocketAddrV4;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::Serialize;
use tokio::sync::{broadcast, watch, OwnedMutexGuard};
use uuid::Uuid;

use diskora_storage::{
    ChapCredentials, ErrorCode, Iqn, IqnPrefix, Storage, StorageClient, StorageError, TargetInfo,
    VolumeInfo, VolumeName,
};

use games::GameLun;

use crate::config::StorageConfig;
use crate::db::{Assignment, Client, ClientStore, StoreError, Writeback};
use crate::mac::MacAddress;
use bootstorm::{Admission, Samples, Scheduler};
use catalog::{Catalog, NewSession, Session, SessionState, Snapshot, SnapshotState};
use jobs::{Job, Jobs, Outcome};

/// A failed storage operation, with a stable code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpError {
    pub code: &'static str,
    pub message: String,
}

impl OpError {
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    pub fn not_found(what: &str) -> Self {
        Self::new("not_found", format!("{what} not found"))
    }

    pub fn invalid(message: impl Into<String>) -> Self {
        Self::new("invalid_request", message)
    }

    pub fn state(message: impl Into<String>) -> Self {
        Self::new("invalid_state", message)
    }
}

impl std::fmt::Display for OpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

impl From<StoreError> for OpError {
    fn from(err: StoreError) -> Self {
        tracing::error!(error = %err, "catalog operation failed");
        Self::new("catalog_unavailable", err.to_string())
    }
}

impl From<StorageError> for OpError {
    fn from(err: StorageError) -> Self {
        let code = match &err {
            StorageError::Unavailable(_) => "helper_unavailable",
            StorageError::Protocol(_) => "backend_failed",
            StorageError::Cancelled => "cancelled",
            StorageError::Remote { code, .. } => match code {
                ErrorCode::Busy => "storage_busy",
                ErrorCode::NotFound => "backend_not_found",
                ErrorCode::InvalidRequest => "invalid_request",
                ErrorCode::PathNotAllowed => "path_not_allowed",
                ErrorCode::OwnershipMismatch => "ownership_mismatch",
                ErrorCode::Exists => "backend_exists",
                ErrorCode::Forbidden => "helper_forbidden",
                ErrorCode::Backend => "backend_failed",
                ErrorCode::Cancelled => "cancelled",
            },
        };
        Self::new(code, err.to_string())
    }
}

pub type OpResult<T> = Result<T, OpError>;

/// A state change, for `GET /api/v1/events`.
#[derive(Debug, Clone, Serialize)]
pub struct Event {
    pub seq: u64,
    pub kind: &'static str,
    pub id: Uuid,
    pub state: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// One async mutex per resource key (`client:<id>`, `image:<id>`).
#[derive(Default)]
struct KeyedLocks(Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>);

impl KeyedLocks {
    async fn lock(&self, key: &str) -> OwnedMutexGuard<()> {
        let m = self
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(key.to_owned())
            .or_default()
            .clone();
        m.lock_owned().await
    }
}

pub fn client_resource(id: Uuid) -> String {
    format!("client:{id}")
}

pub fn image_resource(id: Uuid) -> String {
    format!("image:{id}")
}

/// What the boot listener should do for a system-disk client.
#[derive(Debug)]
pub enum BootPlan {
    Sanboot(SanbootTarget),
    /// Ask again after `after_seconds`: a previous session of this client is
    /// still logged in, or BootStorm admission deferred it.
    Retry {
        reason: String,
        after_seconds: u32,
    },
    /// Policy: nothing to boot (no published version, wrong state).
    Refuse(String),
    /// Storage cannot serve this client right now.
    Unavailable(String),
}

#[derive(Debug)]
pub struct SanbootTarget {
    pub session_id: Uuid,
    pub version_number: i64,
    pub image_name: String,
    pub writeback: Writeback,
    pub portal: SocketAddrV4,
    pub target_iqn: String,
    pub initiator_iqn: String,
    pub chap: ChapCredentials,
    /// Game disks exported as LUNs 1 and up.
    pub games: Vec<GameLun>,
    /// Games that could not be served this boot, and why.
    pub notes: Vec<String>,
}

/// Summary of a reconciliation pass.
#[derive(Debug, Default, Clone, Serialize)]
pub struct ReconcileReport {
    pub sessions_checked: usize,
    pub sessions_ready: usize,
    pub sessions_removed: usize,
    pub sessions_unknown: Vec<Uuid>,
    pub snapshots_settled: usize,
    pub drafts_retired: usize,
    pub game_disks_checked: usize,
    pub game_disks_unknown: Vec<Uuid>,
    pub interrupted_jobs: Vec<Uuid>,
}

pub struct StorageService {
    pub catalog: Catalog,
    pub clients: ClientStore,
    pub storage: StorageClient,
    pub config: StorageConfig,
    pub jobs: Jobs,
    locks: KeyedLocks,
    events: broadcast::Sender<Event>,
    event_seq: AtomicU64,
    /// Turns true at shutdown; open event streams end on it.
    closed: watch::Sender<bool>,
    pub scheduler: Scheduler,
    provisioning: tokio::sync::Semaphore,
    /// How long preparing a boot took (ms), for admitted boots.
    prepare_ms: Mutex<Samples>,
}

pub const BOOT_ACTOR: &str = "boot-listener";

/// Longest a boot waits for a provisioning slot before it is told to retry.
const PROVISION_WAIT: Duration = Duration::from_secs(5);

fn random_secret() -> String {
    const ALPHABET: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz23456789";
    let mut out = String::with_capacity(16);
    while out.len() < 16 {
        let mut bytes = [0u8; 32];
        getrandom::getrandom(&mut bytes).expect("system random source");
        for b in bytes {
            if usize::from(b) < 256 - 256 % ALPHABET.len() && out.len() < 16 {
                out.push(char::from(ALPHABET[usize::from(b) % ALPHABET.len()]));
            }
        }
    }
    out
}

/// `client-<12 hex digits>`: the initiator suffix and CHAP user for a MAC.
pub fn client_tag(mac: MacAddress) -> String {
    format!("client-{}", mac.to_string().replace(':', ""))
}

impl StorageService {
    pub fn new(
        clients: ClientStore,
        backend: Arc<dyn Storage>,
        config: StorageConfig,
    ) -> Arc<Self> {
        let pool = clients.pool().clone();
        let (events, _) = broadcast::channel(256);
        Arc::new(Self {
            catalog: Catalog::new(pool.clone()),
            clients,
            storage: StorageClient::new(backend),
            jobs: Jobs::new(pool),
            locks: KeyedLocks::default(),
            events,
            event_seq: AtomicU64::new(0),
            closed: watch::channel(false).0,
            scheduler: Scheduler::new(config.bootstorm.clone()),
            provisioning: tokio::sync::Semaphore::new(config.bootstorm.max_provisioning),
            prepare_ms: Mutex::new(Samples::default()),
            config,
        })
    }

    pub fn subscribe(&self) -> broadcast::Receiver<Event> {
        self.events.subscribe()
    }

    /// Resolves once [`Self::close`] is called.
    pub fn closed(&self) -> impl std::future::Future<Output = ()> + Send + 'static {
        let mut rx = self.closed.subscribe();
        async move {
            let _ = rx.wait_for(|closed| *closed).await;
        }
    }

    /// Ends open event streams so the admin listener can drain.
    pub fn close(&self) {
        self.closed.send_replace(true);
    }

    pub(crate) fn emit(
        &self,
        kind: &'static str,
        id: Uuid,
        state: impl Into<String>,
        detail: Option<String>,
    ) {
        let seq = self.event_seq.fetch_add(1, Ordering::SeqCst) + 1;
        let _ = self.events.send(Event {
            seq,
            kind,
            id,
            state: state.into(),
            detail,
        });
    }

    pub(crate) async fn lock(&self, key: &str) -> OwnedMutexGuard<()> {
        self.locks.lock(key).await
    }

    fn initiator_prefix(&self) -> &IqnPrefix {
        &self.config.initiator_prefix
    }

    /// Starts `job_workers` workers. They stop when `shutdown` turns true.
    pub fn spawn_workers(
        self: &Arc<Self>,
        shutdown: watch::Receiver<bool>,
    ) -> Vec<tokio::task::JoinHandle<()>> {
        (0..self.config.job_workers)
            .map(|_| {
                let service = self.clone();
                let mut shutdown = shutdown.clone();
                tokio::spawn(async move {
                    loop {
                        if *shutdown.borrow() {
                            return;
                        }
                        match service.jobs.claim().await {
                            Ok(Some(job)) => service.run_job(job).await,
                            Ok(None) => {
                                let queued = service.jobs.queued.notified();
                                tokio::select! {
                                    () = queued => {}
                                    () = tokio::time::sleep(Duration::from_secs(1)) => {}
                                    // Err: the server dropped its sender.
                                    changed = shutdown.changed() => if changed.is_err() { return; },
                                }
                            }
                            Err(err) => {
                                tracing::error!(error = %err, "cannot claim a job");
                                tokio::time::sleep(Duration::from_secs(1)).await;
                            }
                        }
                    }
                })
            })
            .collect()
    }

    async fn run_job(&self, job: Job) {
        self.emit("job", job.id, "running", Some(job.kind.clone()));
        tracing::info!(job.id = %job.id, kind = %job.kind, resource = %job.resource, "job started");
        let result = ops::run(self, &job).await;
        let outcome = match result {
            Ok(value) => Outcome::Succeeded(value),
            Err(err) if err.code == "cancelled" => Outcome::Cancelled {
                message: err.message,
            },
            Err(err) => Outcome::Failed {
                code: err.code.to_owned(),
                message: err.message,
            },
        };
        let (audit_outcome, detail) = match &outcome {
            Outcome::Succeeded(_) => ("succeeded", None),
            Outcome::Failed { code, message } => ("failed", Some(format!("{code}: {message}"))),
            Outcome::Cancelled { message } => ("failed", Some(format!("cancelled: {message}"))),
        };
        match self.jobs.finish(job.id, outcome).await {
            Ok(done) => {
                tracing::info!(job.id = %done.id, kind = %done.kind, state = done.state.as_str(),
                    error = ?done.error_code, "job finished");
                self.emit("job", done.id, done.state.as_str(), done.error_code.clone());
            }
            Err(err) => {
                tracing::error!(job.id = %job.id, error = %err, "cannot record job outcome")
            }
        }
        let _ = self
            .catalog
            .audit(
                &job.actor,
                &job.kind,
                &job.resource,
                audit_outcome,
                &job.correlation_id,
                Some(job.id),
                detail.as_deref(),
            )
            .await;
    }

    /// Refuses new allocations once the pool reaches a threshold. `extra` is
    /// data about to be written (an import's size), checked against the data
    /// threshold as well.
    pub async fn admit(&self, extra: u64) -> OpResult<()> {
        let pool = self.storage.pool_status().await?;
        let max_data = self.config.max_data_percent;
        let max_meta = self.config.max_metadata_percent;
        if pool.data_percent >= max_data || pool.metadata_percent >= max_meta {
            return Err(OpError::new(
                "pool_full",
                format!(
                    "thin pool {}/{} is at {:.1}% data and {:.1}% metadata; new allocations \
                     stop at {max_data}% data or {max_meta}% metadata",
                    pool.volume_group, pool.thin_pool, pool.data_percent, pool.metadata_percent
                ),
            ));
        }
        if extra > 0 && pool.size_bytes > 0 {
            let projected =
                (pool.used_bytes().saturating_add(extra)) as f64 * 100.0 / pool.size_bytes as f64;
            if projected >= max_data {
                return Err(OpError::new(
                    "pool_full",
                    format!(
                        "writing {extra} bytes would take thin pool data usage to {projected:.1}% \
                         (limit {max_data}%)"
                    ),
                ));
            }
        }
        Ok(())
    }

    // ---- boot ----

    /// Prepares a system-disk client's session and export for this boot,
    /// subject to BootStorm admission.
    pub async fn prepare_boot(&self, client: &Client) -> BootPlan {
        let Some(Assignment::SystemDisk {
            image_id,
            version_id: pin,
            writeback,
        }) = client.assignment()
        else {
            return BootPlan::Refuse("not assigned system-disk".into());
        };
        if let Admission::Defer {
            position,
            waiting,
            booting,
            retry_after,
        } = self.scheduler.request(client.id, &client.mac.to_string())
        {
            return BootPlan::Retry {
                reason: format!(
                    "boot storm: {booting} booting, this client is {} of {waiting} waiting",
                    position + 1
                ),
                after_seconds: retry_after,
            };
        }
        let plan = self
            .prepare_admitted(client, image_id, pin, writeback)
            .await;
        if !matches!(plan, BootPlan::Sanboot(_)) {
            // Not booting from storage after all: free the slot.
            self.scheduler.release(client.id);
        }
        plan
    }

    fn retry_after(&self, mac: MacAddress) -> u32 {
        let retry = self.config.bootstorm.retry_seconds;
        retry + bootstorm::jitter(&mac.to_string(), retry)
    }

    /// Recent prepare-boot latencies of admitted boots, in milliseconds.
    pub fn prepare_latency(&self) -> bootstorm::Percentiles {
        self.prepare_ms
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .summary()
    }

    async fn prepare_admitted(
        &self,
        client: &Client,
        image_id: Uuid,
        pin: Option<Uuid>,
        writeback: Writeback,
    ) -> BootPlan {
        let Ok(Ok(_permit)) =
            tokio::time::timeout(PROVISION_WAIT, self.provisioning.acquire()).await
        else {
            return BootPlan::Retry {
                reason: "storage is preparing other clients".into(),
                after_seconds: self.retry_after(client.mac),
            };
        };
        let started = tokio::time::Instant::now();
        let _guard = self.lock(&client_resource(client.id)).await;
        let plan = match self.prepare_locked(client, image_id, pin, writeback).await {
            Ok(plan) => plan,
            Err(err) => match err.code {
                "storage_busy" | "session_attached" => BootPlan::Retry {
                    reason: err.message,
                    after_seconds: self.retry_after(client.mac),
                },
                "no_published_version" | "invalid_state" | "not_found" => {
                    BootPlan::Refuse(err.message)
                }
                _ => BootPlan::Unavailable(err.to_string()),
            },
        };
        if matches!(plan, BootPlan::Sanboot(_)) {
            let ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
            self.prepare_ms
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(ms);
        }
        plan
    }

    async fn prepare_locked(
        &self,
        client: &Client,
        image_id: Uuid,
        pin: Option<Uuid>,
        writeback: Writeback,
    ) -> OpResult<BootPlan> {
        let mut live = self.catalog.live_session(client.id).await?;
        if let Some(s) = &live {
            if s.state != SessionState::Ready {
                let s = self.reconcile_session(s.clone()).await?;
                live = (s.state != SessionState::Removed).then_some(s);
            }
        }
        if let Some(s) = &live {
            if s.state == SessionState::Unknown {
                return Ok(BootPlan::Unavailable(format!(
                    "session {} needs recovery: {}",
                    s.id,
                    s.detail.as_deref().unwrap_or("backend state unknown")
                )));
            }
            // A disposable session serves one boot. A session whose writeback
            // mode no longer matches the assignment is replaced only when it is
            // disposable: persistent and maintenance data wait for a reset.
            if s.writeback == Writeback::Disposable
                && (s.boot_count > 0 || s.writeback != writeback)
            {
                self.discard(s, BOOT_ACTOR, "disposable session replaced at boot")
                    .await?;
                live = None;
            } else if s.writeback != writeback {
                tracing::warn!(client.id = %client.id, session = %s.id, session.writeback = %s.writeback,
                    assigned = %writeback, "assignment changed; existing session kept until reset");
            }
        }
        let session = match live {
            Some(s) => s,
            None => {
                let image = self
                    .catalog
                    .image_by_id(image_id)
                    .await?
                    .ok_or_else(|| OpError::not_found("assigned image"))?;
                let version_id = pin.or(image.published_version_id).ok_or_else(|| {
                    OpError::new(
                        "no_published_version",
                        format!("image {} has no published version", image.name),
                    )
                })?;
                self.provision(client, version_id, writeback, None, None)
                    .await?
            }
        };
        let mut notes = Vec::new();
        let games = self.prepare_games(client, &session, &mut notes).await?;
        let target = self.export_with(&session, &games).await?;
        tracing::debug!(client.id = %client.id, target = %target.iqn, luns = games.len(), "export ready");
        let session = self.catalog.record_boot(session.id).await?;
        for game in &games {
            self.catalog.record_game_boot(game.disk.id).await?;
        }
        let version = self
            .catalog
            .version(session.version_id)
            .await?
            .ok_or_else(|| OpError::not_found("session version"))?;
        let image = self
            .catalog
            .image_by_id(version.image_id)
            .await?
            .ok_or_else(|| OpError::not_found("session image"))?;
        Ok(BootPlan::Sanboot(SanbootTarget {
            session_id: session.id,
            version_number: version.number,
            image_name: image.name,
            writeback: session.writeback,
            portal: self.config.portal,
            target_iqn: target.iqn.to_string(),
            initiator_iqn: session.initiator_iqn.clone(),
            chap: ChapCredentials::new(session.chap_user.clone(), session.chap_secret.clone())
                .map_err(|e| OpError::new("catalog_unavailable", e.to_string()))?,
            games: games
                .into_iter()
                .map(|g| GameLun {
                    lun: g.lun,
                    image_name: g.image_name,
                    version_number: g.version_number,
                    writeback: g.disk.writeback,
                })
                .collect(),
            notes,
        }))
    }

    /// Creates a session: a writable thin snapshot of `source` (the version's
    /// base, or a retained snapshot when restoring). The caller holds the
    /// client lock.
    pub(crate) async fn provision(
        &self,
        client: &Client,
        version_id: Uuid,
        writeback: Writeback,
        restore: Option<&Snapshot>,
        actor: Option<&str>,
    ) -> OpResult<Session> {
        let version = self
            .catalog
            .version(version_id)
            .await?
            .ok_or_else(|| OpError::not_found("version"))?;
        if !version.bootable() {
            return Err(OpError::state(format!(
                "version {} is {}; only validated or published versions boot",
                version.number, version.state
            )));
        }
        let source = match restore {
            Some(snap) => snap.volume_ref()?,
            None => version.volume_ref()?,
        }
        .ok_or_else(|| OpError::state("the source volume's identity is not recorded"))?;
        self.admit(0).await?;

        let tag = client_tag(client.mac);
        let initiator = Iqn::with_suffix(self.initiator_prefix(), &tag)
            .map_err(|e| OpError::invalid(e.to_string()))?;
        let secret = random_secret();
        let id = Uuid::new_v4();
        let session = self
            .catalog
            .insert_session(&NewSession {
                id,
                client_id: client.id,
                version_id,
                writeback,
                initiator_iqn: initiator.as_str(),
                chap_user: &tag,
                chap_secret: &secret,
                restored_from: restore.map(|s| s.id),
            })
            .await?
            .ok_or_else(|| {
                OpError::state(
                    "the client already has a live session, or the version stopped being bootable",
                )
            })?;
        let actor = actor.unwrap_or(BOOT_ACTOR);
        let correlation = id.to_string();
        let resource = format!("session:{id}");
        let _ = self
            .catalog
            .audit(
                actor,
                "session.provision",
                &resource,
                "requested",
                &correlation,
                None,
                None,
            )
            .await;
        match self
            .storage
            .volume_snapshot(&source, &session.volume()?)
            .await
        {
            Ok(info) => {
                self.catalog.set_session_volume(id, &info.uuid).await?;
            }
            Err(err) => {
                let err = OpError::from(err);
                let settled = self.reconcile_session(session).await?;
                let _ = self
                    .catalog
                    .audit(
                        actor,
                        "session.provision",
                        &resource,
                        "failed",
                        &correlation,
                        None,
                        Some(&err.to_string()),
                    )
                    .await;
                self.emit(
                    "session",
                    id,
                    settled.state.as_str(),
                    Some(err.code.to_owned()),
                );
                return Err(err);
            }
        }
        let session = self
            .catalog
            .set_session_state(id, SessionState::Ready, None)
            .await?;
        let _ = self
            .catalog
            .audit(
                actor,
                "session.provision",
                &resource,
                "succeeded",
                &correlation,
                None,
                None,
            )
            .await;
        tracing::info!(client.id = %client.id, session = %id, version = version.number, %writeback, "session provisioned");
        self.emit("session", id, "ready", None);
        Ok(session)
    }

    /// Verified detach, then removal of the private volume. A client still
    /// logged in leaves everything as it was and answers `session_attached`.
    /// The caller holds the client lock.
    pub(crate) async fn discard(&self, session: &Session, actor: &str, why: &str) -> OpResult<()> {
        let resource_name = format!("session:{}", session.id);
        let correlation_id = Uuid::new_v4().to_string();
        let (resource, correlation) = (resource_name.as_str(), correlation_id.as_str());
        let _ = self
            .catalog
            .audit(
                actor,
                "session.discard",
                resource,
                "requested",
                correlation,
                None,
                Some(why),
            )
            .await;
        self.catalog
            .set_session_state(session.id, SessionState::Resetting, Some(why))
            .await?;
        let fail = |err: OpError| async move {
            let _ = self
                .catalog
                .audit(
                    actor,
                    "session.discard",
                    resource,
                    "failed",
                    correlation,
                    None,
                    Some(&err.to_string()),
                )
                .await;
            Err(err)
        };
        match self.storage.target_remove(&session.target()?).await {
            Ok(()) => {}
            Err(err) if err.is(ErrorCode::NotFound) => {}
            Err(err) if err.is(ErrorCode::Busy) => {
                self.catalog
                    .set_session_state(session.id, SessionState::Ready, Some("still logged in"))
                    .await?;
                return fail(OpError::new(
                    "session_attached",
                    format!(
                        "the client is still logged in to session {}: {err}",
                        session.id
                    ),
                ))
                .await;
            }
            Err(err) => {
                let err = OpError::from(err);
                self.catalog
                    .set_session_state(
                        session.id,
                        SessionState::Unknown,
                        Some(&format!("detach failed: {err}")),
                    )
                    .await?;
                self.emit("session", session.id, "unknown", Some(err.code.to_owned()));
                return fail(err).await;
            }
        }
        let Some(volume) = session.volume_ref()? else {
            let err = OpError::new(
                "ownership_unknown",
                "the session volume's UUID was never recorded",
            );
            self.catalog
                .set_session_state(session.id, SessionState::Unknown, Some(&err.message))
                .await?;
            return fail(err).await;
        };
        match self.storage.volume_remove(&volume).await {
            Ok(()) => {}
            Err(err) if err.is(ErrorCode::NotFound) => {}
            Err(err) => {
                let err = OpError::from(err);
                self.catalog
                    .set_session_state(
                        session.id,
                        SessionState::Unknown,
                        Some(&format!("remove failed: {err}")),
                    )
                    .await?;
                self.emit("session", session.id, "unknown", Some(err.code.to_owned()));
                return fail(err).await;
            }
        }
        self.catalog.remove_session(session.id, Some(why)).await?;
        let _ = self
            .catalog
            .audit(
                actor,
                "session.discard",
                resource,
                "succeeded",
                correlation,
                None,
                None,
            )
            .await;
        self.emit("session", session.id, "removed", None);
        tracing::info!(session = %session.id, client.id = %session.client_id, why, "session discarded");
        Ok(())
    }

    // ---- reconciliation ----

    async fn backend_view(&self) -> OpResult<(Vec<VolumeInfo>, Vec<TargetInfo>)> {
        Ok((
            self.storage.volume_list().await?,
            self.storage.target_list().await?,
        ))
    }

    /// Settles one session against what the helper lists.
    pub async fn reconcile_session(&self, session: Session) -> OpResult<Session> {
        let (volumes, targets) = self.backend_view().await?;
        self.reconcile_with(session, &volumes, &targets).await
    }

    async fn reconcile_with(
        &self,
        session: Session,
        volumes: &[VolumeInfo],
        targets: &[TargetInfo],
    ) -> OpResult<Session> {
        let name = session.volume()?;
        let volume = volumes.iter().find(|v| v.name == name);
        let target = targets
            .iter()
            .find(|t| t.name.as_str() == session.target_name);
        // present: Some(true) ours, Some(false) a different object, None absent.
        let ours = match (volume, &session.volume_uuid) {
            (None, _) => None,
            (Some(v), Some(uuid)) => Some(&v.uuid == uuid),
            (Some(_), None) => Some(false),
        };
        let (state, detail): (SessionState, Option<String>) = match (session.state, ours, target) {
            (SessionState::Removed, ..) => return Ok(session),
            (_, Some(false), _) => (
                SessionState::Unknown,
                Some(if session.volume_uuid.is_some() {
                    format!("{name} exists with a different UUID")
                } else {
                    format!("{name} exists but its UUID was never recorded; adopt or forget it")
                }),
            ),
            (_, Some(true), _) => (SessionState::Ready, None),
            (_, None, Some(_)) => (
                SessionState::Unknown,
                Some(format!(
                    "export {} exists without its volume",
                    session.target_name
                )),
            ),
            // Data a client was meant to keep is gone: say so and wait for an
            // operator to forget the session, rather than hand out a fresh disk.
            (SessionState::Unknown, None, None) if session.writeback != Writeback::Disposable => (
                SessionState::Unknown,
                session
                    .detail
                    .clone()
                    .or_else(|| Some(format!("{name} is missing from the pool"))),
            ),
            // Nothing was created yet, a removal finished, or disposable data
            // that was going to be discarded anyway.
            (
                SessionState::Provisioning | SessionState::Resetting | SessionState::Unknown,
                None,
                None,
            ) => {
                self.catalog
                    .remove_session(session.id, Some("reconciled: nothing left on the backend"))
                    .await?;
                self.emit("session", session.id, "removed", Some("reconciled".into()));
                return Ok(self.catalog.session(session.id).await?.unwrap_or(session));
            }
            (SessionState::Ready, None, None) => (
                SessionState::Unknown,
                Some(format!("{name} is missing from the pool")),
            ),
        };
        if state == session.state && detail == session.detail {
            return Ok(session);
        }
        tracing::warn!(session = %session.id, from = %session.state, to = %state, detail = ?detail, "session reconciled");
        let updated = self
            .catalog
            .set_session_state(session.id, state, detail.as_deref())
            .await?;
        self.emit("session", session.id, state.as_str(), detail);
        Ok(updated)
    }

    async fn reconcile_snapshot(&self, snap: Snapshot, volumes: &[VolumeInfo]) -> OpResult<bool> {
        let name = snap.volume()?;
        let present = volumes.iter().find(|v| v.name == name);
        let ours = match (present, &snap.volume_uuid) {
            (None, _) => None,
            (Some(v), Some(uuid)) => Some(&v.uuid == uuid),
            (Some(_), None) => Some(false),
        };
        let next = match (snap.state, ours) {
            (_, None) => SnapshotState::Deleted,
            (_, Some(false)) => SnapshotState::Unknown,
            (
                SnapshotState::Deleting | SnapshotState::Creating | SnapshotState::Unknown,
                Some(true),
            ) => {
                if present.is_some_and(|v| v.read_only) {
                    SnapshotState::Ready
                } else {
                    SnapshotState::Unknown
                }
            }
            (state, Some(true)) => state,
        };
        if next == snap.state {
            return Ok(false);
        }
        self.catalog.set_snapshot(snap.id, next, None).await?;
        self.emit(
            "snapshot",
            snap.id,
            next.as_str(),
            Some("reconciled".into()),
        );
        Ok(true)
    }

    /// At startup, before any worker runs: jobs a previous process left
    /// `running` are failed, then everything is reconciled.
    pub async fn recover_at_startup(&self) -> OpResult<ReconcileReport> {
        let mut interrupted = Vec::new();
        for job in self.jobs.fail_interrupted().await? {
            tracing::warn!(job.id = %job.id, kind = %job.kind, "job interrupted by a restart");
            self.emit("job", job.id, "failed", Some("interrupted".into()));
            interrupted.push(job.id);
        }
        let mut report = self.reconcile_all().await?;
        report.interrupted_jobs = interrupted;
        Ok(report)
    }

    /// Settles sessions and snapshots against the helper, and retires drafts
    /// when no job is running. Safe while jobs run.
    pub async fn reconcile_all(&self) -> OpResult<ReconcileReport> {
        let mut report = ReconcileReport::default();
        let (volumes, targets) = self.backend_view().await?;
        for session in self.catalog.live_sessions().await? {
            report.sessions_checked += 1;
            // A boot or job may be changing this session right now; settle it
            // under the same lock, against a fresh read.
            let _guard = self.lock(&client_resource(session.client_id)).await;
            let Some(session) = self.catalog.session(session.id).await? else {
                continue;
            };
            let settled = if session.state == SessionState::Ready {
                self.reconcile_with(session, &volumes, &targets).await?
            } else {
                self.reconcile_session(session).await?
            };
            match settled.state {
                SessionState::Ready => report.sessions_ready += 1,
                SessionState::Removed => report.sessions_removed += 1,
                SessionState::Unknown => report.sessions_unknown.push(settled.id),
                _ => {}
            }
        }
        for snap in self.catalog.unsettled_snapshots().await? {
            let _guard = self.lock(&client_resource(snap.client_id)).await;
            let volumes = self.storage.volume_list().await?;
            let Some(snap) = self.catalog.snapshot(snap.id).await? else {
                continue;
            };
            if self.reconcile_snapshot(snap, &volumes).await? {
                report.snapshots_settled += 1;
            }
        }
        for disk in self.catalog.all_live_game_disks().await? {
            report.game_disks_checked += 1;
            let _guard = self.lock(&client_resource(disk.client_id)).await;
            let Some(disk) = self.catalog.game_disk(disk.id).await? else {
                continue;
            };
            let settled = if disk.state == SessionState::Ready {
                self.reconcile_game_with(disk, &volumes).await?
            } else {
                self.reconcile_game_disk(disk).await?
            };
            if settled.state == SessionState::Unknown {
                report.game_disks_unknown.push(settled.id);
            }
        }
        report.drafts_retired = ops::retire_orphan_drafts(self, &volumes).await?;
        Ok(report)
    }

    /// Operator recovery of an `unknown` session: `adopt` records the UUID of
    /// the volume that carries the session's name, then reconciles; `forget`
    /// marks the session removed without touching the backend (anything left
    /// is listed as an orphan).
    pub async fn recover_session(
        &self,
        id: Uuid,
        adopt: bool,
        actor: &str,
        correlation: &str,
    ) -> OpResult<Session> {
        let session = self
            .catalog
            .session(id)
            .await?
            .ok_or_else(|| OpError::not_found("session"))?;
        let _guard = self.lock(&client_resource(session.client_id)).await;
        if session.state != SessionState::Unknown {
            return Err(OpError::state(format!(
                "session {id} is {}, not unknown",
                session.state
            )));
        }
        let resource = format!("session:{id}");
        let result = if adopt {
            let name = session.volume()?;
            let volume = self
                .storage
                .volume_list()
                .await?
                .into_iter()
                .find(|v| v.name == name)
                .ok_or_else(|| OpError::not_found(&format!("volume {name}")))?;
            self.catalog.set_session_volume(id, &volume.uuid).await?;
            let refreshed = self
                .catalog
                .session(id)
                .await?
                .ok_or_else(|| OpError::not_found("session"))?;
            self.reconcile_session(refreshed).await?
        } else {
            self.catalog
                .remove_session(id, Some("forgotten by an operator"))
                .await?;
            self.emit("session", id, "removed", Some("forgotten".into()));
            self.catalog
                .session(id)
                .await?
                .ok_or_else(|| OpError::not_found("session"))?
        };
        let action = if adopt {
            "session.adopt"
        } else {
            "session.forget"
        };
        let _ = self
            .catalog
            .audit(
                actor,
                action,
                &resource,
                "succeeded",
                correlation,
                None,
                Some(result.state.as_str()),
            )
            .await;
        Ok(result)
    }

    /// Helper volumes the catalog does not account for.
    pub async fn orphans(&self) -> OpResult<Vec<VolumeInfo>> {
        let volumes = self.storage.volume_list().await?;
        let known = self.known_volume_names().await?;
        Ok(volumes
            .into_iter()
            .filter(|v| !known.contains(v.name.as_str()))
            .collect())
    }

    async fn known_volume_names(&self) -> OpResult<std::collections::HashSet<String>> {
        use sqlx::Row;
        let rows = sqlx::query(
            "SELECT volume_name FROM image_versions WHERE volume_uuid IS NOT NULL OR state <> 'retired' \
             UNION SELECT volume_name FROM storage_sessions WHERE state <> 'removed' \
             UNION SELECT volume_name FROM snapshots WHERE state <> 'deleted' \
             UNION SELECT volume_name FROM game_disks WHERE state <> 'removed'",
        )
        .fetch_all(self.catalog.pool())
        .await
        .map_err(StoreError::from)?;
        rows.iter()
            .map(|r| {
                r.try_get::<String, _>(0)
                    .map_err(|e| OpError::from(StoreError::from(e)))
            })
            .collect()
    }

    /// For the volume listing: what each name belongs to.
    pub async fn volume_owner(&self, name: &VolumeName) -> OpResult<Option<String>> {
        use sqlx::Row;
        let row = sqlx::query(
            "SELECT 'version:' || id FROM image_versions WHERE volume_name = ?1 \
             UNION ALL SELECT 'session:' || id FROM storage_sessions WHERE volume_name = ?1 \
             UNION ALL SELECT 'snapshot:' || id FROM snapshots WHERE volume_name = ?1 \
             UNION ALL SELECT 'game-disk:' || id FROM game_disks WHERE volume_name = ?1 LIMIT 1",
        )
        .bind(name.as_str())
        .fetch_optional(self.catalog.pool())
        .await
        .map_err(StoreError::from)?;
        Ok(row.map(|r| r.get::<String, _>(0)))
    }
}
