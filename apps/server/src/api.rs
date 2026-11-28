//! Admin listener: unauthenticated liveness plus the token-protected API.

use std::sync::Arc;

use axum::extract::rejection::JsonRejection;
use axum::extract::{DefaultBodyLimit, Path, Request, State};
use axum::http::{header, HeaderValue, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use serde_json::json;
use uuid::Uuid;

use crate::auth::AdminToken;
use crate::db::{Assignment, Client, ClientStore, Profile, StoreError, Writeback};
use crate::storage::StorageService;

const MAX_ADMIN_BODY: usize = 16 * 1024;

/// Whether the boot side of the service is usable, decided at startup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BootReadiness {
    Disabled,
    Ready,
    /// Boot is enabled but its required configuration failed (for example an
    /// artifact checksum mismatch). The boot listener is not started.
    Unavailable(String),
}

#[derive(Clone)]
pub struct AdminState {
    pub store: ClientStore,
    pub token: Arc<AdminToken>,
    pub boot: Arc<BootReadiness>,
    /// Present when `[storage]` is configured.
    pub storage: Option<Arc<StorageService>>,
}

pub fn admin_router(state: AdminState) -> Router {
    let api = Router::new()
        .route("/health", get(health))
        .route("/clients", get(list_clients))
        .route("/clients/{id}/enroll", post(enroll_client))
        .route("/clients/{id}/assignment", put(assign_client))
        .merge(crate::storage::api::routes())
        .route_layer(middleware::from_fn_with_state(state.clone(), require_token));

    Router::new()
        .route("/healthz", get(healthz))
        .nest("/api/v1", api)
        .layer(DefaultBodyLimit::max(MAX_ADMIN_BODY))
        .with_state(state)
}

async fn healthz() -> Json<serde_json::Value> {
    Json(json!({ "status": "ok" }))
}

async fn require_token(State(state): State<AdminState>, request: Request, next: Next) -> Response {
    let authorized = request
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| state.token.matches_header(v));
    if !authorized {
        tracing::warn!(path = %request.uri().path(), "rejected unauthenticated admin request");
        let mut response = ApiError::new(
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            "a valid bearer token is required",
        )
        .into_response();
        response
            .headers_mut()
            .insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
        return response;
    }
    next.run(request).await
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Readiness {
    pub status: String,
    pub catalog: String,
    pub boot: String,
    /// `disabled`, `ok`, or `unavailable` (the helper did not answer).
    #[serde(default = "disabled")]
    pub storage: String,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub detail: Option<String>,
}

fn disabled() -> String {
    "disabled".to_owned()
}

async fn health(State(state): State<AdminState>) -> (StatusCode, Json<Readiness>) {
    let catalog_ok = match state.store.ping().await {
        Ok(()) => true,
        Err(err) => {
            tracing::error!(error = %err, "catalog readiness check failed");
            false
        }
    };
    let (boot, detail) = match state.boot.as_ref() {
        BootReadiness::Disabled => ("disabled", None),
        BootReadiness::Ready => ("ok", None),
        BootReadiness::Unavailable(reason) => ("unavailable", Some(reason.clone())),
    };
    let (storage, storage_detail) = match &state.storage {
        None => ("disabled", None),
        Some(service) => match service.storage.pool_status().await {
            Ok(_) => ("ok", None),
            Err(err) => {
                tracing::error!(error = %err, "storage readiness check failed");
                ("unavailable", Some(err.to_string()))
            }
        },
    };
    let ready = catalog_ok && boot != "unavailable" && storage != "unavailable";
    let body = Readiness {
        status: if ready { "ready" } else { "unavailable" }.to_owned(),
        catalog: if catalog_ok { "ok" } else { "unavailable" }.to_owned(),
        boot: boot.to_owned(),
        storage: storage.to_owned(),
        detail: detail.or(storage_detail),
    };
    let status = if ready {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };
    (status, Json(body))
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ClientList {
    pub clients: Vec<Client>,
}

async fn list_clients(State(state): State<AdminState>) -> Result<Json<ClientList>, ApiError> {
    Ok(Json(ClientList {
        clients: state.store.list().await?,
    }))
}

async fn enroll_client(
    State(state): State<AdminState>,
    Path(id): Path<String>,
) -> Result<Json<Client>, ApiError> {
    let id = parse_client_id(&id)?;
    let client = state.store.enroll(id).await?;
    tracing::info!(client.id = %client.id, client.mac = %client.mac, actor = "admin-token", "client enrolled");
    Ok(Json(client))
}

/// `{"profile":"linux-diagnostic"}`, or
/// `{"profile":"system-disk","image":"<name or id>","writeback":"persistent"}`
/// with an optional `"version": <number>` pin.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssignmentRequest {
    pub profile: Profile,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub writeback: Option<Writeback>,
}

async fn assign_client(
    State(state): State<AdminState>,
    Path(id): Path<String>,
    body: Result<Json<AssignmentRequest>, JsonRejection>,
) -> Result<Json<Client>, ApiError> {
    let id = parse_client_id(&id)?;
    let Json(request) = body.map_err(|rejection| {
        ApiError::new(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            format!(
                "expected {{\"profile\":\"linux-diagnostic\"}} or {{\"profile\":\"system-disk\",\
                 \"image\":\"<name>\",\"writeback\":\"disposable|persistent|maintenance\"}}: {}",
                rejection.body_text()
            ),
        )
    })?;
    let assignment = match request.profile {
        Profile::LinuxDiagnostic => {
            if request.image.is_some() || request.version.is_some() || request.writeback.is_some() {
                return Err(ApiError::new(
                    StatusCode::BAD_REQUEST,
                    "invalid_request",
                    "image, version and writeback apply to system-disk only",
                ));
            }
            Assignment::LinuxDiagnostic
        }
        Profile::SystemDisk => {
            let storage = state
                .storage
                .as_ref()
                .ok_or_else(crate::storage::api::storage_disabled)?;
            let (Some(key), Some(writeback)) = (&request.image, request.writeback) else {
                return Err(ApiError::new(
                    StatusCode::BAD_REQUEST,
                    "invalid_request",
                    "system-disk needs an image and a writeback mode",
                ));
            };
            let image = storage.catalog.image(key).await?.ok_or_else(|| {
                ApiError::new(
                    StatusCode::NOT_FOUND,
                    "image_not_found",
                    format!("no image {key:?}"),
                )
            })?;
            if image.kind != crate::storage::catalog::ImageKind::System {
                return Err(ApiError::new(
                    StatusCode::BAD_REQUEST,
                    "invalid_request",
                    format!(
                        "image {} is a game image; assign it with PUT \
                         /api/v1/clients/{{id}}/games/{{game}}",
                        image.name
                    ),
                ));
            }
            let version_id = match request.version {
                None => None,
                Some(number) => Some(
                    storage
                        .catalog
                        .version_by_number(image.id, number)
                        .await?
                        .ok_or_else(|| {
                            ApiError::new(
                                StatusCode::NOT_FOUND,
                                "version_not_found",
                                format!("image {} has no version {number}", image.name),
                            )
                        })?
                        .id,
                ),
            };
            Assignment::SystemDisk {
                image_id: image.id,
                version_id,
                writeback,
            }
        }
    };
    let client = state.store.set_assignment(id, assignment).await?;
    tracing::info!(client.id = %client.id, profile = %request.profile, image = ?client.image_id,
        version = ?client.version_id, writeback = ?client.writeback, actor = "admin-token",
        "client assigned");
    if let Some(storage) = &state.storage {
        let _ = storage
            .catalog
            .audit(
                crate::storage::api::ACTOR,
                "client.assign",
                &crate::storage::client_resource(client.id),
                "succeeded",
                &Uuid::new_v4().to_string(),
                None,
                Some(request.profile.as_str()),
            )
            .await;
    }
    Ok(Json(client))
}

fn parse_client_id(raw: &str) -> Result<Uuid, ApiError> {
    Uuid::parse_str(raw).map_err(|_| {
        ApiError::new(
            StatusCode::BAD_REQUEST,
            "invalid_client_id",
            "client id must be a UUID",
        )
    })
}

/// JSON error body: `{"error":{"code":"...","message":"..."}}`. Codes are
/// stable; messages are for humans.
#[derive(Debug)]
pub struct ApiError {
    status: StatusCode,
    code: &'static str,
    message: String,
}

impl ApiError {
    pub fn new(status: StatusCode, code: &'static str, message: impl Into<String>) -> Self {
        Self {
            status,
            code,
            message: message.into(),
        }
    }
}

impl From<StoreError> for ApiError {
    fn from(err: StoreError) -> Self {
        match err {
            StoreError::NotFound => {
                Self::new(StatusCode::NOT_FOUND, "client_not_found", err.to_string())
            }
            StoreError::NotEnrolled => {
                Self::new(StatusCode::CONFLICT, "client_not_enrolled", err.to_string())
            }
            StoreError::ImageNotFound => {
                Self::new(StatusCode::NOT_FOUND, "image_not_found", err.to_string())
            }
            StoreError::VersionMismatch(_) => Self::new(
                StatusCode::CONFLICT,
                "version_not_bootable",
                "the pinned version must be a validated or published version of the image",
            ),
            other => {
                tracing::error!(error = %other, "catalog operation failed");
                Self::new(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "catalog_unavailable",
                    "the catalog is unavailable",
                )
            }
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let body = json!({ "error": { "code": self.code, "message": self.message } });
        (self.status, Json(body)).into_response()
    }
}
