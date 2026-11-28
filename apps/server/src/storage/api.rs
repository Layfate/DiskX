//! Storage routes on the admin API (bearer token required).
//!
//! Anything that changes the backend runs as a durable job: the route checks
//! the request, records the job and answers `202` with it. `GET /jobs/{id}`
//! (optionally `?wait=<seconds>`) and `GET /events` report progress.
//!
//! A job request may carry `Idempotency-Key`. Repeating it with the same
//! request returns the original job (`Idempotent-Replayed: true`); reusing it
//! for a different request answers `409 idempotency_conflict`. Every response
//! echoes `X-Correlation-Id` (taken from the request when valid), and the
//! audit log records it.

use std::convert::Infallible;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::rejection::JsonRejection;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode};
use axum::response::sse::{Event as SseEvent, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use futures_util::Stream;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::broadcast::error::RecvError;
use uuid::Uuid;

use super::catalog::{Image, ImageKind, Publication, Session, Snapshot, Version, VersionState};
use super::games::{AssignError, GameAssignment, GameDisk};
use super::jobs::{Job, JobSpec, SubmitError, Submitted};
use super::ops::{self, ImportFormat};
use super::{client_resource, image_resource, OpError, ReconcileReport, StorageService};
use crate::api::{AdminState, ApiError};

pub const ACTOR: &str = "admin-token";
const CORRELATION: HeaderName = HeaderName::from_static("x-correlation-id");
const IDEMPOTENCY: HeaderName = HeaderName::from_static("idempotency-key");
const REPLAYED: HeaderName = HeaderName::from_static("idempotent-replayed");
const MAX_WAIT_SECONDS: u64 = 60;

pub fn routes() -> Router<AdminState> {
    Router::new()
        .route("/storage", get(storage_status))
        .route("/storage/reconcile", post(reconcile))
        .route("/storage/orphans", get(orphans))
        .route("/storage/metrics", get(metrics))
        .route("/storage/cache", get(cache_status))
        .route("/storage/cache/attach", post(cache_attach))
        .route("/storage/cache/detach", post(cache_detach))
        .route("/images", get(list_images).post(create_image))
        .route("/images/import", post(import_image))
        .route("/images/{image}", get(show_image))
        .route("/images/{image}/publish", post(publish_image))
        .route("/images/{image}/rollback", post(rollback_image))
        .route("/images/{image}/update", post(update_image))
        .route(
            "/images/{image}/versions/{number}/retire",
            post(retire_version),
        )
        .route(
            "/images/{image}/versions/{number}/export",
            post(export_version),
        )
        .route("/sessions", get(list_sessions))
        .route("/sessions/{id}/recover", post(recover_session))
        .route("/clients/{id}/session", get(client_session))
        .route("/clients/{id}/reset", post(reset_client))
        .route(
            "/clients/{id}/snapshots",
            get(list_snapshots).post(create_snapshot),
        )
        .route(
            "/clients/{id}/snapshots/{snapshot}",
            delete(delete_snapshot),
        )
        .route("/clients/{id}/restore", post(restore_client))
        .route("/clients/{id}/promote", post(promote_client))
        .route("/clients/{id}/games", get(client_games))
        .route(
            "/clients/{id}/games/{game}",
            axum::routing::put(assign_game).delete(unassign_game),
        )
        .route("/clients/{id}/games/{game}/reset", post(reset_game))
        .route("/clients/{id}/games/{game}/promote", post(promote_game))
        .route("/game-disks/{id}/recover", post(recover_game_disk))
        .route("/jobs", get(list_jobs))
        .route("/jobs/{id}", get(show_job))
        .route("/jobs/{id}/cancel", post(cancel_job))
        .route("/events", get(events))
        .route("/audit", get(audit))
}

impl From<OpError> for ApiError {
    fn from(err: OpError) -> Self {
        let status = match err.code {
            "not_found" | "backend_not_found" => StatusCode::NOT_FOUND,
            "invalid_request" | "path_not_allowed" => StatusCode::BAD_REQUEST,
            "invalid_state"
            | "version_in_use"
            | "session_attached"
            | "session_unknown"
            | "storage_busy"
            | "ownership_mismatch"
            | "ownership_unknown"
            | "backend_exists"
            | "no_published_version"
            | "no_previous_version" => StatusCode::CONFLICT,
            "pool_full" => StatusCode::INSUFFICIENT_STORAGE,
            "helper_unavailable" | "catalog_unavailable" | "storage_disabled" => {
                StatusCode::SERVICE_UNAVAILABLE
            }
            _ => StatusCode::BAD_GATEWAY,
        };
        Self::new(status, err.code, err.message)
    }
}

fn storage(state: &AdminState) -> Result<&Arc<StorageService>, ApiError> {
    state.storage.as_ref().ok_or_else(storage_disabled)
}

pub fn storage_disabled() -> ApiError {
    ApiError::new(
        StatusCode::SERVICE_UNAVAILABLE,
        "storage_disabled",
        "no [storage] section is configured",
    )
}

fn bad_request(message: impl Into<String>) -> ApiError {
    ApiError::new(StatusCode::BAD_REQUEST, "invalid_request", message)
}

fn parse_id(raw: &str, what: &'static str) -> Result<Uuid, ApiError> {
    Uuid::parse_str(raw).map_err(|_| {
        ApiError::new(
            StatusCode::BAD_REQUEST,
            "invalid_id",
            format!("{what} id must be a UUID"),
        )
    })
}

fn body<T>(body: Result<Json<T>, JsonRejection>, expected: &str) -> Result<T, ApiError> {
    body.map(|Json(v)| v)
        .map_err(|r| bad_request(format!("expected {expected}: {}", r.body_text())))
}

/// The request's correlation ID if it is a reasonable token, else a new one.
fn correlation(headers: &HeaderMap) -> String {
    headers
        .get(&CORRELATION)
        .and_then(|v| v.to_str().ok())
        .filter(|v| {
            (1..=128).contains(&v.len())
                && v.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b':'))
        })
        .map_or_else(|| Uuid::new_v4().to_string(), str::to_owned)
}

fn idempotency_key(headers: &HeaderMap) -> Result<Option<String>, ApiError> {
    let Some(raw) = headers.get(&IDEMPOTENCY) else {
        return Ok(None);
    };
    let key = raw
        .to_str()
        .ok()
        .filter(|k| (1..=128).contains(&k.len()) && k.bytes().all(|b| b.is_ascii_graphic()))
        .ok_or_else(|| bad_request("Idempotency-Key must be 1-128 printable ASCII characters"))?;
    Ok(Some(key.to_owned()))
}

fn with_correlation(mut response: Response, correlation: &str) -> Response {
    if let Ok(v) = HeaderValue::from_str(correlation) {
        response.headers_mut().insert(CORRELATION, v);
    }
    response
}

/// Records a job and answers `202` with it.
async fn submit(
    service: &StorageService,
    headers: &HeaderMap,
    kind: &'static str,
    resource: String,
    payload: Value,
) -> Result<Response, ApiError> {
    submit_at(service, headers, kind, resource, payload, None).await
}

/// Like [`submit`], for a job that must not start before `not_before`.
async fn submit_at(
    service: &StorageService,
    headers: &HeaderMap,
    kind: &'static str,
    resource: String,
    payload: Value,
    not_before: Option<String>,
) -> Result<Response, ApiError> {
    let correlation = correlation(headers);
    let key = idempotency_key(headers)?;
    let spec = JobSpec {
        kind,
        resource: resource.clone(),
        payload,
        actor: ACTOR,
        correlation_id: &correlation,
        idempotency_key: key.as_deref(),
        not_before,
    };
    let submitted = service.jobs.submit(spec).await.map_err(|err| match err {
        SubmitError::Conflict(key) => ApiError::new(
            StatusCode::CONFLICT,
            "idempotency_conflict",
            format!("Idempotency-Key {key:?} was already used for a different request"),
        ),
        SubmitError::Store(err) => ApiError::from(err),
    })?;
    let (job, replayed) = match submitted {
        Submitted::Created(job) => {
            let _ = service
                .catalog
                .audit(
                    ACTOR,
                    kind,
                    &resource,
                    "requested",
                    &job.correlation_id,
                    Some(job.id),
                    job.not_before
                        .as_ref()
                        .map(|at| format!("scheduled for {at}"))
                        .as_deref(),
                )
                .await;
            service.emit("job", job.id, "queued", Some(kind.to_owned()));
            (job, false)
        }
        Submitted::Replayed(job) => (job, true),
    };
    let correlation = job.correlation_id.clone();
    let mut response = (StatusCode::ACCEPTED, Json(job)).into_response();
    if replayed {
        response
            .headers_mut()
            .insert(REPLAYED, HeaderValue::from_static("true"));
    }
    Ok(with_correlation(response, &correlation))
}

async fn image_by_key(service: &StorageService, key: &str) -> Result<Image, ApiError> {
    service.catalog.image(key).await?.ok_or_else(|| {
        ApiError::new(
            StatusCode::NOT_FOUND,
            "image_not_found",
            format!("no image {key:?}"),
        )
    })
}

async fn version_by_number(
    service: &StorageService,
    image: &Image,
    number: i64,
) -> Result<Version, ApiError> {
    service
        .catalog
        .version_by_number(image.id, number)
        .await?
        .ok_or_else(|| {
            ApiError::new(
                StatusCode::NOT_FOUND,
                "version_not_found",
                format!("image {} has no version {number}", image.name),
            )
        })
}

async fn known_client(state: &AdminState, id: Uuid) -> Result<(), ApiError> {
    match state.store.get(id).await? {
        Some(_) => Ok(()),
        None => Err(ApiError::new(
            StatusCode::NOT_FOUND,
            "client_not_found",
            "client not found",
        )),
    }
}

// ---- pool and reconciliation ----

#[derive(Debug, Serialize, Deserialize)]
pub struct StorageStatus {
    pub pool: diskora_storage::PoolStatus,
    pub max_data_percent: f64,
    pub max_metadata_percent: f64,
    /// False once either threshold is reached: new sessions, imports and
    /// snapshots are refused.
    pub admitting: bool,
    pub portal: String,
}

async fn storage_status(State(state): State<AdminState>) -> Result<Json<StorageStatus>, ApiError> {
    let service = storage(&state)?;
    let pool = service.storage.pool_status().await.map_err(OpError::from)?;
    let c = &service.config;
    Ok(Json(StorageStatus {
        admitting: pool.data_percent < c.max_data_percent
            && pool.metadata_percent < c.max_metadata_percent,
        pool,
        max_data_percent: c.max_data_percent,
        max_metadata_percent: c.max_metadata_percent,
        portal: c.portal.to_string(),
    }))
}

async fn reconcile(
    State(state): State<AdminState>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let service = storage(&state)?;
    let correlation = correlation(&headers);
    let report: ReconcileReport = service.reconcile_all().await?;
    let _ = service
        .catalog
        .audit(
            ACTOR,
            "storage.reconcile",
            "storage",
            "succeeded",
            &correlation,
            None,
            Some(&json!(report).to_string()),
        )
        .await;
    Ok(with_correlation(Json(report).into_response(), &correlation))
}

#[derive(Debug, Serialize, Deserialize)]
pub struct OrphanList {
    pub volumes: Vec<diskora_storage::VolumeInfo>,
}

async fn orphans(State(state): State<AdminState>) -> Result<Json<OrphanList>, ApiError> {
    let service = storage(&state)?;
    Ok(Json(OrphanList {
        volumes: service.orphans().await?,
    }))
}

/// Boot admission, boot preparation latency and pool usage, for dashboards
/// and benchmarks. `pool` is absent when the helper cannot be asked.
#[derive(Debug, Serialize, Deserialize)]
pub struct StorageMetrics {
    pub bootstorm: super::bootstorm::BootstormStatus,
    pub prepare_ms: super::bootstorm::Percentiles,
    pub live_sessions: usize,
    pub pool: Option<diskora_storage::PoolStatus>,
    pub cache: Option<CacheView>,
}

/// The read cache, with its hit ratio.
#[derive(Debug, Serialize, Deserialize)]
pub struct CacheView {
    #[serde(flatten)]
    pub status: diskora_storage::CacheStatus,
    pub read_hit_ratio: Option<f64>,
}

impl From<diskora_storage::CacheStatus> for CacheView {
    fn from(status: diskora_storage::CacheStatus) -> Self {
        Self {
            read_hit_ratio: status.read_hit_ratio(),
            status,
        }
    }
}

async fn cache_status(State(state): State<AdminState>) -> Result<Json<CacheView>, ApiError> {
    let service = storage(&state)?;
    let status = service
        .storage
        .cache_status()
        .await
        .map_err(OpError::from)?;
    Ok(Json(status.into()))
}

async fn cache_attach(
    State(state): State<AdminState>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let service = storage(&state)?;
    let status = service
        .storage
        .cache_status()
        .await
        .map_err(OpError::from)?;
    if !status.configured {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            "cache_not_configured",
            "no cache_volume is configured in the helper's helper.toml",
        ));
    }
    submit(
        service,
        &headers,
        ops::CACHE_ATTACH,
        ops::POOL_RESOURCE.to_owned(),
        json!({}),
    )
    .await
}

async fn cache_detach(
    State(state): State<AdminState>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let service = storage(&state)?;
    submit(
        service,
        &headers,
        ops::CACHE_DETACH,
        ops::POOL_RESOURCE.to_owned(),
        json!({}),
    )
    .await
}

async fn metrics(State(state): State<AdminState>) -> Result<Json<StorageMetrics>, ApiError> {
    let service = storage(&state)?;
    Ok(Json(StorageMetrics {
        bootstorm: service.scheduler.status(),
        prepare_ms: service.prepare_latency(),
        live_sessions: service.catalog.live_sessions().await?.len(),
        pool: service.storage.pool_status().await.ok(),
        cache: service.storage.cache_status().await.ok().map(Into::into),
    }))
}

// ---- images ----

#[derive(Debug, Serialize, Deserialize)]
pub struct ImageView {
    #[serde(flatten)]
    pub image: Image,
    pub published_version: Option<i64>,
    pub versions: Vec<Version>,
    /// The most recent moves of the published pointer, newest first.
    #[serde(default)]
    pub publications: Vec<Publication>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ImageList {
    pub images: Vec<ImageView>,
}

async fn image_view(service: &StorageService, image: Image) -> Result<ImageView, ApiError> {
    let versions = service.catalog.versions(image.id).await?;
    let published_version = image
        .published_version_id
        .and_then(|id| versions.iter().find(|v| v.id == id).map(|v| v.number));
    let publications = service.catalog.publications(image.id, 20).await?;
    Ok(ImageView {
        image,
        published_version,
        versions,
        publications,
    })
}

async fn list_images(State(state): State<AdminState>) -> Result<Json<ImageList>, ApiError> {
    let service = storage(&state)?;
    let mut images = Vec::new();
    for image in service.catalog.images().await? {
        images.push(image_view(service, image).await?);
    }
    Ok(Json(ImageList { images }))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateImage {
    name: String,
    /// `system` (the default) or `game`.
    #[serde(default)]
    kind: Option<ImageKind>,
}

fn image_name_ok(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && name
            .bytes()
            .next()
            .is_some_and(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        && name.bytes().all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'-')
        })
        && Uuid::parse_str(name).is_err()
}

async fn create_image(
    State(state): State<AdminState>,
    headers: HeaderMap,
    request: Result<Json<CreateImage>, JsonRejection>,
) -> Result<Response, ApiError> {
    let service = storage(&state)?;
    let request = body(request, r#"{"name":"<image name>","kind":"system|game"}"#)?;
    if !image_name_ok(&request.name) {
        return Err(bad_request(
            "image names are 1-64 of a-z, 0-9, '.', '_', '-', starting with a letter or digit",
        ));
    }
    let image = service
        .catalog
        .create_image(&request.name, request.kind.unwrap_or(ImageKind::System))
        .await?
        .ok_or_else(|| {
            ApiError::new(
                StatusCode::CONFLICT,
                "image_exists",
                format!("an image named {:?} exists", request.name),
            )
        })?;
    let correlation = correlation(&headers);
    let _ = service
        .catalog
        .audit(
            ACTOR,
            "image.create",
            &format!("image:{}", image.id),
            "succeeded",
            &correlation,
            None,
            Some(&format!("{} ({})", image.name, image.kind)),
        )
        .await;
    service.emit("image", image.id, "created", Some(image.name.clone()));
    let view = image_view(service, image).await?;
    Ok(with_correlation(
        (StatusCode::CREATED, Json(view)).into_response(),
        &correlation,
    ))
}

async fn show_image(
    State(state): State<AdminState>,
    Path(key): Path<String>,
) -> Result<Json<ImageView>, ApiError> {
    let service = storage(&state)?;
    let image = image_by_key(service, &key).await?;
    Ok(Json(image_view(service, image).await?))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ImportRequest {
    image: String,
    path: PathBuf,
    format: ImportFormat,
    #[serde(default)]
    wim_index: Option<u32>,
    #[serde(default)]
    size_bytes: Option<u64>,
    #[serde(default)]
    os_build: Option<String>,
    #[serde(default)]
    driver_profile: Option<String>,
    #[serde(default)]
    note: Option<String>,
}

fn short_text(name: &str, value: Option<&String>) -> Result<(), ApiError> {
    match value {
        Some(v) if v.len() > 256 || v.chars().any(char::is_control) => Err(bad_request(format!(
            "{name} must be at most 256 characters with no control characters"
        ))),
        _ => Ok(()),
    }
}

async fn import_image(
    State(state): State<AdminState>,
    headers: HeaderMap,
    request: Result<Json<ImportRequest>, JsonRejection>,
) -> Result<Response, ApiError> {
    let service = storage(&state)?;
    let r = body(
        request,
        r#"{"image":"<name>","path":"/abs/path","format":"raw|vhd|vhdx|wim"}"#,
    )?;
    if !crate::config::is_absolute_unixlike(&r.path) {
        return Err(bad_request("path must be absolute"));
    }
    match r.format {
        ImportFormat::Wim => {
            if r.wim_index.unwrap_or(0) == 0 {
                return Err(bad_request("a WIM import needs wim_index (1 or more)"));
            }
            if r.size_bytes.unwrap_or(0) < 1 << 30 {
                return Err(bad_request(
                    "a WIM import needs size_bytes of at least 1 GiB",
                ));
            }
        }
        _ if r.wim_index.is_some() || r.size_bytes.is_some() => {
            return Err(bad_request(
                "wim_index and size_bytes apply to WIM imports only",
            ))
        }
        _ => {}
    }
    short_text("os_build", r.os_build.as_ref())?;
    short_text("driver_profile", r.driver_profile.as_ref())?;
    short_text("note", r.note.as_ref())?;
    let image = image_by_key(service, &r.image).await?;
    if image.kind == ImageKind::Game && r.format == ImportFormat::Wim {
        return Err(bad_request(
            "a WIM import builds a Windows system disk; game images take raw, vhd or vhdx",
        ));
    }
    let payload = ops::ImportPayload {
        image_id: image.id,
        path: r.path,
        format: r.format,
        wim_index: r.wim_index,
        size_bytes: r.size_bytes,
        os_build: r.os_build,
        driver_profile: r.driver_profile,
        note: r.note,
    };
    submit(
        service,
        &headers,
        ops::IMAGE_IMPORT,
        image_resource(image.id),
        json!(payload),
    )
    .await
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct PublishRequest {
    version: i64,
    /// Scheduled promotion: do not publish before this time
    /// (`YYYY-MM-DDTHH:MM[:SS]`, UTC unless it ends in `±HH:MM`).
    #[serde(default)]
    at: Option<String>,
}

/// Longest a promotion may be scheduled ahead.
const MAX_SCHEDULE_DAYS: i64 = 366;

/// Normalizes a scheduled time; it must be in the future and within
/// [`MAX_SCHEDULE_DAYS`].
async fn schedule(service: &StorageService, at: Option<&str>) -> Result<Option<String>, ApiError> {
    let Some(at) = at else {
        return Ok(None);
    };
    let bad = || {
        bad_request(format!(
            "at must be a future time like 2026-12-01T03:00:00Z (or with a ±HH:MM offset), \
             at most {MAX_SCHEDULE_DAYS} days ahead"
        ))
    };
    if at.len() > 40 || at.chars().any(char::is_control) {
        return Err(bad());
    }
    let (normalized, future) = service.jobs.normalize_time(at).await?.ok_or_else(bad)?;
    let within = sqlx::query_scalar::<_, i64>(&format!(
        "SELECT ?1 <= strftime('%Y-%m-%dT%H:%M:%fZ', 'now', '+{MAX_SCHEDULE_DAYS} days')"
    ))
    .bind(&normalized)
    .fetch_one(service.catalog.pool())
    .await
    .map_err(crate::db::StoreError::from)?
        == 1;
    if !future || !within {
        return Err(bad());
    }
    Ok(Some(normalized))
}

async fn publish_image(
    State(state): State<AdminState>,
    Path(key): Path<String>,
    headers: HeaderMap,
    request: Result<Json<PublishRequest>, JsonRejection>,
) -> Result<Response, ApiError> {
    let service = storage(&state)?;
    let r = body(request, r#"{"version":<number>,"at":"<optional time>"}"#)?;
    let not_before = schedule(service, r.at.as_deref()).await?;
    let image = image_by_key(service, &key).await?;
    let version = version_by_number(service, &image, r.version).await?;
    if !version.bootable() {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            "invalid_state",
            format!(
                "version {} is {}; only a validated version can be published",
                version.number, version.state
            ),
        ));
    }
    let payload = ops::VersionPayload {
        image_id: image.id,
        version_id: version.id,
    };
    submit_at(
        service,
        &headers,
        ops::IMAGE_PUBLISH,
        image_resource(image.id),
        json!(payload),
        not_before,
    )
    .await
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RollbackRequest {
    /// A version that was published before; by default the one that was live
    /// before the current one.
    #[serde(default)]
    version: Option<i64>,
}

async fn rollback_image(
    State(state): State<AdminState>,
    Path(key): Path<String>,
    headers: HeaderMap,
    request: Option<Json<RollbackRequest>>,
) -> Result<Response, ApiError> {
    let service = storage(&state)?;
    let r = request.map(|Json(r)| r).unwrap_or_default();
    let image = image_by_key(service, &key).await?;
    let version = match r.version {
        Some(number) => {
            let v = version_by_number(service, &image, number).await?;
            if v.state != VersionState::Published {
                return Err(ApiError::new(
                    StatusCode::CONFLICT,
                    "invalid_state",
                    format!(
                        "version {number} is {}; a rollback returns to a version that was \
                         published before",
                        v.state
                    ),
                ));
            }
            v
        }
        None => service
            .catalog
            .rollback_target(image.id)
            .await?
            .ok_or_else(|| {
                ApiError::from(OpError::new(
                    "no_previous_version",
                    format!("image {} has no earlier published version", image.name),
                ))
            })?,
    };
    if Some(version.id) == image.published_version_id {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            "invalid_state",
            format!("version {} is already published", version.number),
        ));
    }
    let payload = ops::VersionPayload {
        image_id: image.id,
        version_id: version.id,
    };
    submit(
        service,
        &headers,
        ops::IMAGE_ROLLBACK,
        image_resource(image.id),
        json!(payload),
    )
    .await
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct UpdateRequest {
    path: PathBuf,
    /// The version to start from; by default the published one.
    #[serde(default)]
    from_version: Option<i64>,
    #[serde(default)]
    note: Option<String>,
}

/// GameSync staged update: a new version made from a RAW source of the same
/// size, writing only what differs from the parent.
async fn update_image(
    State(state): State<AdminState>,
    Path(key): Path<String>,
    headers: HeaderMap,
    request: Result<Json<UpdateRequest>, JsonRejection>,
) -> Result<Response, ApiError> {
    let service = storage(&state)?;
    let r = body(
        request,
        r#"{"path":"/abs/path","from_version":<optional number>}"#,
    )?;
    if !crate::config::is_absolute_unixlike(&r.path) {
        return Err(bad_request("path must be absolute"));
    }
    short_text("note", r.note.as_ref())?;
    let image = image_by_key(service, &key).await?;
    let parent = match r.from_version {
        Some(number) => version_by_number(service, &image, number).await?,
        None => {
            let id = image.published_version_id.ok_or_else(|| {
                ApiError::from(OpError::new(
                    "no_published_version",
                    format!(
                        "image {} has no published version; name one with from_version",
                        image.name
                    ),
                ))
            })?;
            service
                .catalog
                .version(id)
                .await?
                .ok_or_else(|| ApiError::from(OpError::not_found("version")))?
        }
    };
    if !parent.bootable() {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            "invalid_state",
            format!(
                "version {} is {}; updates start from a validated or published version",
                parent.number, parent.state
            ),
        ));
    }
    let payload = ops::UpdatePayload {
        image_id: image.id,
        parent_id: parent.id,
        path: r.path,
        note: r.note,
    };
    submit(
        service,
        &headers,
        ops::IMAGE_UPDATE,
        image_resource(image.id),
        json!(payload),
    )
    .await
}

async fn retire_version(
    State(state): State<AdminState>,
    Path((key, number)): Path<(String, i64)>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let service = storage(&state)?;
    let image = image_by_key(service, &key).await?;
    let version = version_by_number(service, &image, number).await?;
    let refs = service.catalog.version_references(version.id).await?;
    if refs.any() {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            "version_in_use",
            refs.describe(version.number),
        ));
    }
    let payload = ops::VersionPayload {
        image_id: image.id,
        version_id: version.id,
    };
    submit(
        service,
        &headers,
        ops::IMAGE_RETIRE,
        image_resource(image.id),
        json!(payload),
    )
    .await
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ExportRequest {
    path: PathBuf,
}

async fn export_version(
    State(state): State<AdminState>,
    Path((key, number)): Path<(String, i64)>,
    headers: HeaderMap,
    request: Result<Json<ExportRequest>, JsonRejection>,
) -> Result<Response, ApiError> {
    let service = storage(&state)?;
    let r = body(request, r#"{"path":"/abs/path"}"#)?;
    if !crate::config::is_absolute_unixlike(&r.path) {
        return Err(bad_request("path must be absolute"));
    }
    let image = image_by_key(service, &key).await?;
    let version = version_by_number(service, &image, number).await?;
    let payload = ops::ExportPayload {
        image_id: image.id,
        version_id: version.id,
        path: r.path,
    };
    submit(
        service,
        &headers,
        ops::IMAGE_EXPORT,
        image_resource(image.id),
        json!(payload),
    )
    .await
}

// ---- sessions ----

#[derive(Debug, Serialize, Deserialize)]
pub struct SessionList {
    pub sessions: Vec<Session>,
}

async fn list_sessions(State(state): State<AdminState>) -> Result<Json<SessionList>, ApiError> {
    let service = storage(&state)?;
    Ok(Json(SessionList {
        sessions: service.catalog.live_sessions().await?,
    }))
}

/// A client's live session with what the helper sees right now.
#[derive(Debug, Serialize, Deserialize)]
pub struct SessionView {
    pub session: Option<Session>,
    /// Initiators logged in to the export now; absent when the helper could
    /// not be asked.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub logged_in: Option<Vec<String>>,
}

async fn client_session(
    State(state): State<AdminState>,
    Path(id): Path<String>,
) -> Result<Json<SessionView>, ApiError> {
    let service = storage(&state)?;
    let id = parse_id(&id, "client")?;
    known_client(&state, id).await?;
    let session = service.catalog.live_session(id).await?;
    let logged_in = match &session {
        Some(s) => match s.target() {
            Ok(target) => match service.storage.target_sessions(&target).await {
                Ok(list) => Some(list.iter().map(ToString::to_string).collect()),
                Err(err) if err.is(diskora_storage::ErrorCode::NotFound) => Some(Vec::new()),
                Err(_) => None,
            },
            Err(_) => None,
        },
        None => None,
    };
    Ok(Json(SessionView { session, logged_in }))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RecoverRequest {
    action: RecoverAction,
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "lowercase")]
enum RecoverAction {
    Adopt,
    Forget,
}

async fn recover_session(
    State(state): State<AdminState>,
    Path(id): Path<String>,
    headers: HeaderMap,
    request: Result<Json<RecoverRequest>, JsonRejection>,
) -> Result<Response, ApiError> {
    let service = storage(&state)?;
    let id = parse_id(&id, "session")?;
    let r = body(request, r#"{"action":"adopt|forget"}"#)?;
    let correlation = correlation(&headers);
    let session = service
        .recover_session(
            id,
            matches!(r.action, RecoverAction::Adopt),
            ACTOR,
            &correlation,
        )
        .await?;
    Ok(with_correlation(
        Json(session).into_response(),
        &correlation,
    ))
}

// ---- client storage jobs ----

async fn reset_client(
    State(state): State<AdminState>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let service = storage(&state)?;
    let id = parse_id(&id, "client")?;
    known_client(&state, id).await?;
    let payload = ops::ClientPayload { client_id: id };
    submit(
        service,
        &headers,
        ops::CLIENT_RESET,
        client_resource(id),
        json!(payload),
    )
    .await
}

#[derive(Debug, Serialize, Deserialize)]
pub struct SnapshotList {
    pub snapshots: Vec<Snapshot>,
}

async fn list_snapshots(
    State(state): State<AdminState>,
    Path(id): Path<String>,
) -> Result<Json<SnapshotList>, ApiError> {
    let service = storage(&state)?;
    let id = parse_id(&id, "client")?;
    known_client(&state, id).await?;
    Ok(Json(SnapshotList {
        snapshots: service.catalog.snapshots(id).await?,
    }))
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct SnapshotRequest {
    #[serde(default)]
    label: Option<String>,
    #[serde(default)]
    keep: bool,
}

async fn create_snapshot(
    State(state): State<AdminState>,
    Path(id): Path<String>,
    headers: HeaderMap,
    request: Option<Json<SnapshotRequest>>,
) -> Result<Response, ApiError> {
    let service = storage(&state)?;
    let id = parse_id(&id, "client")?;
    known_client(&state, id).await?;
    let r = request.map(|Json(r)| r).unwrap_or_default();
    if let Some(label) = &r.label {
        if label.len() > 128 || label.chars().any(char::is_control) {
            return Err(bad_request(
                "label must be at most 128 characters with no control characters",
            ));
        }
    }
    let payload = ops::SnapshotPayload {
        client_id: id,
        label: r.label,
        keep: r.keep,
    };
    submit(
        service,
        &headers,
        ops::SNAPSHOT_CREATE,
        client_resource(id),
        json!(payload),
    )
    .await
}

async fn delete_snapshot(
    State(state): State<AdminState>,
    Path((id, snapshot)): Path<(String, String)>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let service = storage(&state)?;
    let id = parse_id(&id, "client")?;
    let snapshot = parse_id(&snapshot, "snapshot")?;
    service
        .catalog
        .snapshot(snapshot)
        .await?
        .filter(|s| s.client_id == id)
        .ok_or_else(|| {
            ApiError::new(
                StatusCode::NOT_FOUND,
                "snapshot_not_found",
                "snapshot not found",
            )
        })?;
    let payload = ops::SnapshotDeletePayload {
        client_id: id,
        snapshot_id: snapshot,
    };
    submit(
        service,
        &headers,
        ops::SNAPSHOT_DELETE,
        client_resource(id),
        json!(payload),
    )
    .await
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RestoreRequest {
    snapshot: Uuid,
}

async fn restore_client(
    State(state): State<AdminState>,
    Path(id): Path<String>,
    headers: HeaderMap,
    request: Result<Json<RestoreRequest>, JsonRejection>,
) -> Result<Response, ApiError> {
    let service = storage(&state)?;
    let id = parse_id(&id, "client")?;
    let r = body(request, r#"{"snapshot":"<snapshot id>"}"#)?;
    known_client(&state, id).await?;
    let payload = ops::RestorePayload {
        client_id: id,
        snapshot_id: r.snapshot,
    };
    submit(
        service,
        &headers,
        ops::CLIENT_RESTORE,
        client_resource(id),
        json!(payload),
    )
    .await
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct PromoteRequest {
    #[serde(default)]
    note: Option<String>,
}

async fn promote_client(
    State(state): State<AdminState>,
    Path(id): Path<String>,
    headers: HeaderMap,
    request: Option<Json<PromoteRequest>>,
) -> Result<Response, ApiError> {
    let service = storage(&state)?;
    let id = parse_id(&id, "client")?;
    known_client(&state, id).await?;
    let r = request.map(|Json(r)| r).unwrap_or_default();
    short_text("note", r.note.as_ref())?;
    let payload = ops::PromotePayload {
        client_id: id,
        note: r.note,
    };
    submit(
        service,
        &headers,
        ops::CLIENT_PROMOTE,
        client_resource(id),
        json!(payload),
    )
    .await
}

// ---- games ----

#[derive(Debug, Serialize, Deserialize)]
pub struct GameView {
    #[serde(flatten)]
    pub assignment: GameAssignment,
    pub image_name: String,
    /// The pinned version's number, if pinned.
    pub version: Option<i64>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ClientGames {
    pub games: Vec<GameView>,
    /// Live game disks, including ones whose assignment was removed (kept
    /// until a reset when persistent).
    pub disks: Vec<GameDisk>,
}

async fn client_games_view(service: &StorageService, id: Uuid) -> Result<ClientGames, ApiError> {
    let mut games = Vec::new();
    for assignment in service.catalog.client_games(id).await? {
        let image = service.catalog.image_by_id(assignment.image_id).await?;
        let version = match assignment.version_id {
            Some(v) => service.catalog.version(v).await?.map(|v| v.number),
            None => None,
        };
        games.push(GameView {
            image_name: image.map_or_else(|| assignment.image_id.to_string(), |i| i.name),
            version,
            assignment,
        });
    }
    Ok(ClientGames {
        games,
        disks: service.catalog.live_game_disks(id).await?,
    })
}

async fn client_games(
    State(state): State<AdminState>,
    Path(id): Path<String>,
) -> Result<Json<ClientGames>, ApiError> {
    let service = storage(&state)?;
    let id = parse_id(&id, "client")?;
    known_client(&state, id).await?;
    Ok(Json(client_games_view(service, id).await?))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct GameAssignRequest {
    lun: u8,
    writeback: crate::db::Writeback,
    /// Pin a version number instead of following the published one.
    #[serde(default)]
    version: Option<i64>,
}

async fn assign_game(
    State(state): State<AdminState>,
    Path((id, game)): Path<(String, String)>,
    headers: HeaderMap,
    request: Result<Json<GameAssignRequest>, JsonRejection>,
) -> Result<Response, ApiError> {
    let service = storage(&state)?;
    let id = parse_id(&id, "client")?;
    let r = body(
        request,
        r#"{"lun":1,"writeback":"disposable|persistent|maintenance","version":<optional>}"#,
    )?;
    if r.lun == 0 || r.lun > diskora_storage::MAX_LUN {
        return Err(bad_request(format!(
            "lun must be 1 to {} (LUN 0 is the system disk)",
            diskora_storage::MAX_LUN
        )));
    }
    let image = service.game_image(&game).await?;
    let version_id = match r.version {
        None => None,
        Some(number) => {
            let v = version_by_number(service, &image, number).await?;
            if !v.bootable() {
                return Err(ApiError::new(
                    StatusCode::CONFLICT,
                    "version_not_bootable",
                    format!(
                        "version {number} is {}; pin a validated or published version",
                        v.state
                    ),
                ));
            }
            Some(v.id)
        }
    };
    let assignment = service
        .catalog
        .set_client_game(id, image.id, r.lun, version_id, r.writeback)
        .await
        .map_err(|err| match err {
            AssignError::ClientNotFound => ApiError::new(
                StatusCode::NOT_FOUND,
                "client_not_found",
                "client not found",
            ),
            AssignError::NotEnrolled => ApiError::new(
                StatusCode::CONFLICT,
                "client_not_enrolled",
                "the client must be enrolled before it can be assigned games",
            ),
            AssignError::LunTaken(lun) => ApiError::new(
                StatusCode::CONFLICT,
                "lun_taken",
                format!("another game uses LUN {lun} on this client"),
            ),
            AssignError::Store(err) => ApiError::from(err),
        })?;
    let correlation = correlation(&headers);
    let _ = service
        .catalog
        .audit(
            ACTOR,
            "client.assign_game",
            &client_resource(id),
            "succeeded",
            &correlation,
            None,
            Some(&format!(
                "{} at LUN {} ({})",
                image.name, assignment.lun, assignment.writeback
            )),
        )
        .await;
    tracing::info!(client.id = %id, game = %image.name, lun = assignment.lun,
        writeback = %assignment.writeback, version = ?assignment.version_id, actor = ACTOR,
        "game assigned");
    let view = client_games_view(service, id).await?;
    Ok(with_correlation(Json(view).into_response(), &correlation))
}

async fn unassign_game(
    State(state): State<AdminState>,
    Path((id, game)): Path<(String, String)>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let service = storage(&state)?;
    let id = parse_id(&id, "client")?;
    known_client(&state, id).await?;
    let image = service.game_image(&game).await?;
    if !service.catalog.delete_client_game(id, image.id).await? {
        return Err(ApiError::new(
            StatusCode::NOT_FOUND,
            "game_not_assigned",
            format!("game {} is not assigned to this client", image.name),
        ));
    }
    let correlation = correlation(&headers);
    let _ = service
        .catalog
        .audit(
            ACTOR,
            "client.unassign_game",
            &client_resource(id),
            "succeeded",
            &correlation,
            None,
            Some(&image.name),
        )
        .await;
    let view = client_games_view(service, id).await?;
    Ok(with_correlation(Json(view).into_response(), &correlation))
}

async fn reset_game(
    State(state): State<AdminState>,
    Path((id, game)): Path<(String, String)>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let service = storage(&state)?;
    let id = parse_id(&id, "client")?;
    known_client(&state, id).await?;
    let image = service.game_image(&game).await?;
    let payload = ops::GamePayload {
        client_id: id,
        image_id: image.id,
        note: None,
    };
    submit(
        service,
        &headers,
        ops::GAME_RESET,
        client_resource(id),
        json!(payload),
    )
    .await
}

async fn promote_game(
    State(state): State<AdminState>,
    Path((id, game)): Path<(String, String)>,
    headers: HeaderMap,
    request: Option<Json<PromoteRequest>>,
) -> Result<Response, ApiError> {
    let service = storage(&state)?;
    let id = parse_id(&id, "client")?;
    known_client(&state, id).await?;
    let r = request.map(|Json(r)| r).unwrap_or_default();
    short_text("note", r.note.as_ref())?;
    let image = service.game_image(&game).await?;
    let payload = ops::GamePayload {
        client_id: id,
        image_id: image.id,
        note: r.note,
    };
    submit(
        service,
        &headers,
        ops::GAME_PROMOTE,
        client_resource(id),
        json!(payload),
    )
    .await
}

async fn recover_game_disk(
    State(state): State<AdminState>,
    Path(id): Path<String>,
    headers: HeaderMap,
    request: Result<Json<RecoverRequest>, JsonRejection>,
) -> Result<Response, ApiError> {
    let service = storage(&state)?;
    let id = parse_id(&id, "game disk")?;
    let r = body(request, r#"{"action":"adopt|forget"}"#)?;
    let correlation = correlation(&headers);
    let disk = service
        .recover_game_disk(
            id,
            matches!(r.action, RecoverAction::Adopt),
            ACTOR,
            &correlation,
        )
        .await?;
    Ok(with_correlation(Json(disk).into_response(), &correlation))
}

// ---- jobs, events, audit ----

#[derive(Debug, Deserialize)]
struct Limit {
    limit: Option<i64>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct JobList {
    pub jobs: Vec<Job>,
}

async fn list_jobs(
    State(state): State<AdminState>,
    Query(q): Query<Limit>,
) -> Result<Json<JobList>, ApiError> {
    let service = storage(&state)?;
    Ok(Json(JobList {
        jobs: service
            .jobs
            .list(q.limit.unwrap_or(50).clamp(1, 500))
            .await?,
    }))
}

#[derive(Debug, Deserialize)]
struct WaitQuery {
    /// Seconds to wait for the job to finish before answering.
    wait: Option<u64>,
}

async fn show_job(
    State(state): State<AdminState>,
    Path(id): Path<String>,
    Query(q): Query<WaitQuery>,
) -> Result<Json<Job>, ApiError> {
    let service = storage(&state)?;
    let id = parse_id(&id, "job")?;
    let job = match q.wait {
        Some(secs) if secs > 0 => {
            service
                .jobs
                .wait(id, Duration::from_secs(secs.min(MAX_WAIT_SECONDS)))
                .await?
        }
        _ => service.jobs.get(id).await?,
    };
    job.map(Json)
        .ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "job_not_found", "job not found"))
}

async fn cancel_job(
    State(state): State<AdminState>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let service = storage(&state)?;
    let id = parse_id(&id, "job")?;
    let job =
        service.jobs.cancel(id).await?.ok_or_else(|| {
            ApiError::new(StatusCode::NOT_FOUND, "job_not_found", "job not found")
        })?;
    let correlation = correlation(&headers);
    let _ = service
        .catalog
        .audit(
            ACTOR,
            "job.cancel",
            &format!("job:{id}"),
            "requested",
            &correlation,
            Some(id),
            Some(job.state.as_str()),
        )
        .await;
    if job.state.is_terminal() {
        service.emit("job", job.id, job.state.as_str(), job.error_code.clone());
    }
    Ok(with_correlation(Json(job).into_response(), &correlation))
}

/// Server-sent events: one `data:` JSON object per state change. A client
/// that falls behind gets a `lagged` event and should re-read what it shows.
async fn events(
    State(state): State<AdminState>,
) -> Result<Sse<impl Stream<Item = Result<SseEvent, Infallible>>>, ApiError> {
    let service = storage(&state)?;
    let rx = service.subscribe();
    let closed = Box::pin(service.closed());
    let stream = futures_util::stream::unfold((rx, closed), |(mut rx, mut closed)| async move {
        let next = tokio::select! {
            () = &mut closed => return None,
            next = rx.recv() => next,
        };
        let event = match next {
            Ok(ev) => SseEvent::default()
                .event(ev.kind)
                .id(ev.seq.to_string())
                .json_data(&ev)
                .unwrap_or_else(|_| SseEvent::default().event("error")),
            Err(RecvError::Lagged(missed)) => {
                SseEvent::default().event("lagged").data(missed.to_string())
            }
            Err(RecvError::Closed) => return None,
        };
        Some((Ok(event), (rx, closed)))
    });
    Ok(Sse::new(stream).keep_alive(KeepAlive::default()))
}

#[derive(Debug, Deserialize)]
struct AuditQuery {
    limit: Option<i64>,
    correlation_id: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct AuditList {
    pub entries: Vec<super::catalog::AuditEntry>,
}

async fn audit(
    State(state): State<AdminState>,
    Query(q): Query<AuditQuery>,
) -> Result<Json<AuditList>, ApiError> {
    let service = storage(&state)?;
    Ok(Json(AuditList {
        entries: service
            .catalog
            .audit_log(
                q.limit.unwrap_or(100).clamp(1, 1000),
                q.correlation_id.as_deref(),
            )
            .await?,
    }))
}
