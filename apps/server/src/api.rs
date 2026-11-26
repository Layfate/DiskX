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
use crate::db::{Client, ClientStore, Profile, StoreError};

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
}

pub fn admin_router(state: AdminState) -> Router {
    let api = Router::new()
        .route("/health", get(health))
        .route("/clients", get(list_clients))
        .route("/clients/{id}/enroll", post(enroll_client))
        .route("/clients/{id}/assignment", put(assign_client))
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
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub detail: Option<String>,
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
    let ready = catalog_ok && boot != "unavailable";
    let body = Readiness {
        status: if ready { "ready" } else { "unavailable" }.to_owned(),
        catalog: if catalog_ok { "ok" } else { "unavailable" }.to_owned(),
        boot: boot.to_owned(),
        detail,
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

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssignmentRequest {
    pub profile: Profile,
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
                "expected {{\"profile\":\"linux-diagnostic\"}}: {}",
                rejection.body_text()
            ),
        )
    })?;
    let client = state.store.assign(id, request.profile).await?;
    tracing::info!(client.id = %client.id, profile = %request.profile, actor = "admin-token", "client assigned");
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
