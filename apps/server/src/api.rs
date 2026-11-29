//! Admin listener: unauthenticated liveness plus the token-protected API.

use std::convert::Infallible;
use std::sync::Arc;

use axum::extract::rejection::JsonRejection;
use axum::extract::{DefaultBodyLimit, MatchedPath, Path, Query, Request, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::middleware::{self, Next};
use axum::response::sse::{Event as SseEvent, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use axum::{Extension, Json, Router};
use futures_util::Stream;
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::sync::broadcast::error::RecvError;
use uuid::Uuid;

use crate::access::{self, OperatorError, OperatorStore, Principal, Role};
use crate::auth::{AdminToken, BootstrapToken};
use crate::db::{Assignment, Client, ClientStore, Profile, StoreError, Writeback};
use crate::events::EventBus;
use crate::fleet::{Action, ActionKind, FleetEntry, FleetError, FleetService, FleetSettings};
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
    /// The bootstrap token from the restricted token file (role `admin`).
    pub token: Arc<BootstrapToken>,
    /// Failed authentication attempts per peer address.
    pub auth_failures: Arc<crate::limits::Limiter>,
    pub boot: Arc<BootReadiness>,
    /// Present when `[storage]` is configured.
    pub storage: Option<Arc<StorageService>>,
    pub operators: OperatorStore,
    pub fleet: Arc<FleetService>,
    pub events: Arc<EventBus>,
    /// Non-secret facts about the configuration, for diagnostic bundles.
    pub config_summary: Arc<serde_json::Value>,
    pub backup: Option<Arc<crate::config::BackupConfig>>,
    pub alerts: Arc<crate::alerts::AlertService>,
}

impl AdminState {
    /// State with default fleet settings, no Wake-on-LAN, and the storage
    /// service's event bus (or a new one).
    pub fn new(
        store: ClientStore,
        token: AdminToken,
        boot: BootReadiness,
        storage: Option<Arc<StorageService>>,
    ) -> Self {
        let events = storage
            .as_ref()
            .map_or_else(|| Arc::new(EventBus::new()), |s| s.events.clone());
        let store_pool = store.pool().clone();
        let events_for_alerts = events.clone();
        let fleet = FleetService::new(
            store.clone(),
            events.clone(),
            FleetSettings::default(),
            None,
        );
        Self {
            operators: OperatorStore::new(store.pool().clone()),
            store,
            token: Arc::new(BootstrapToken::fixed(token)),
            auth_failures: Arc::new(default_auth_limiter()),
            boot: Arc::new(boot),
            storage,
            fleet,
            events,
            config_summary: Arc::new(serde_json::Value::Null),
            backup: None,
            alerts: crate::alerts::AlertService::new(store_pool, events_for_alerts, None),
        }
    }
}

/// Ten failed attempts per address, then one more every six seconds.
pub fn default_auth_limiter() -> crate::limits::Limiter {
    crate::limits::Limiter::new(1.0 / 6.0, 10)
}

pub fn admin_router(state: AdminState) -> Router {
    let api = Router::new()
        .route("/health", get(health))
        .route("/whoami", get(whoami))
        .route("/events", get(events))
        .route("/doctor", get(doctor))
        .route("/doctor/bundle", get(doctor_bundle))
        .route("/operators", get(list_operators).post(create_operator))
        .route("/operators/{id}/revoke", post(revoke_operator))
        .route("/operators/{id}/rotate", post(rotate_operator))
        .route("/clients", get(list_clients))
        .route("/clients/{id}/enroll", post(enroll_client))
        .route("/clients/{id}/assignment", put(assign_client))
        .route(
            "/clients/{id}/agent-credential",
            post(issue_agent_credential).delete(revoke_agent_credential),
        )
        .route(
            "/clients/{id}/actions",
            get(list_actions).post(request_action),
        )
        .route("/actions/{id}/cancel", post(cancel_action))
        .route("/fleet", get(fleet))
        .route("/alerts", get(list_alerts))
        .route("/alerts/{id}/ack", post(ack_alert))
        .route("/backups", get(list_backups))
        .merge(crate::storage::api::routes())
        .route_layer(middleware::from_fn_with_state(state.clone(), authorize));

    Router::new()
        .route("/healthz", get(healthz))
        .nest("/api/v1", api)
        .layer(DefaultBodyLimit::max(MAX_ADMIN_BODY))
        .with_state(state)
}

async fn healthz() -> Json<serde_json::Value> {
    Json(json!({ "status": "ok" }))
}

fn unauthorized() -> Response {
    let mut response = ApiError::new(
        StatusCode::UNAUTHORIZED,
        "unauthorized",
        "a valid bearer token is required",
    )
    .into_response();
    response
        .headers_mut()
        .insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
    response
}

/// The principal behind a request's bearer token, if any.
pub async fn resolve(
    state: &AdminState,
    headers: &HeaderMap,
) -> Result<Option<Principal>, StoreError> {
    let Some(presented) = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
    else {
        return Ok(None);
    };
    if state.token.matches_header(presented) {
        return Ok(Some(Principal::bootstrap()));
    }
    match presented.strip_prefix("Bearer ") {
        Some(token) => state.operators.authenticate(token).await,
        None => Ok(None),
    }
}

/// Authenticates the caller, then checks the route's required role.
async fn authorize(State(state): State<AdminState>, mut request: Request, next: Next) -> Response {
    let path = request.uri().path().to_owned();
    let peer = crate::limits::peer(&request);
    // An address that keeps failing is refused before its token is checked.
    if let Some(retry) = peer.and_then(|ip| state.auth_failures.exhausted(ip)) {
        tracing::warn!(?peer, path = %path, "refused admin request: too many failed attempts");
        return crate::limits::too_many(retry);
    }
    let principal = match resolve(&state, request.headers()).await {
        Ok(Some(p)) => p,
        Ok(None) => {
            tracing::warn!(?peer, path = %path, "rejected unauthenticated admin request");
            if let Some(ip) = peer {
                let _ = state.auth_failures.take(ip);
            }
            return unauthorized();
        }
        Err(err) => return ApiError::from(err).into_response(),
    };
    let route = request
        .extensions()
        .get::<MatchedPath>()
        .map(|m| m.as_str().trim_start_matches("/api/v1").to_owned())
        .unwrap_or_default();
    let Some(required) = access::required_role(request.method(), &route) else {
        tracing::error!(route = %route, method = %request.method(), "admin route has no access policy");
        return ApiError::new(
            StatusCode::FORBIDDEN,
            "policy_missing",
            "this route has no access policy and is refused",
        )
        .into_response();
    };
    if principal.role < required {
        tracing::warn!(actor = %principal.name, role = %principal.role, required = %required,
            route = %route, "refused admin request: role too low");
        let correlation = Uuid::new_v4().to_string();
        let _ = crate::storage::catalog::Catalog::new(state.store.pool().clone())
            .audit(
                &principal.name,
                &format!("{} {route}", request.method()),
                "api",
                "refused",
                &correlation,
                None,
                Some(&format!("role {} < {}", principal.role, required)),
            )
            .await;
        return ApiError::new(
            StatusCode::FORBIDDEN,
            "forbidden",
            format!(
                "this action needs the {required} role; you are {}",
                principal.role
            ),
        )
        .into_response();
    }
    let name = principal.name.clone();
    request.extensions_mut().insert(principal);
    access::with_actor(name, next.run(request)).await
}

async fn whoami(Extension(principal): Extension<Principal>) -> Json<Principal> {
    Json(principal)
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
    let before = state.store.get(id).await?;
    let client = state.store.enroll(id).await?;
    let first = before.is_some_and(|c| c.state != crate::db::ClientState::Enrolled);
    if first {
        state.events.publish(
            "client",
            client.id,
            "enrolled",
            Some(client.mac.to_string()),
        );
    }
    tracing::info!(client.id = %client.id, client.mac = %client.mac, actor = %access::actor(), "client enrolled");
    let _ = audit_store(&state)
        .audit(
            &access::actor(),
            "client.enroll",
            &crate::storage::client_resource(client.id),
            "succeeded",
            &Uuid::new_v4().to_string(),
            None,
            Some(&format!(
                "{} {}",
                client.mac,
                if first {
                    "enrolled"
                } else {
                    "already enrolled"
                }
            )),
        )
        .await;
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
        version = ?client.version_id, writeback = ?client.writeback, actor = %access::actor(),
        "client assigned");
    state.events.publish(
        "client",
        client.id,
        "assigned",
        Some(request.profile.as_str().to_owned()),
    );
    let _ = audit_store(&state)
        .audit(
            &access::actor(),
            "client.assign",
            &crate::storage::client_resource(client.id),
            "succeeded",
            &Uuid::new_v4().to_string(),
            None,
            Some(request.profile.as_str()),
        )
        .await;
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

impl From<OperatorError> for ApiError {
    fn from(err: OperatorError) -> Self {
        match err {
            OperatorError::InvalidName => {
                Self::new(StatusCode::BAD_REQUEST, "invalid_request", err.to_string())
            }
            OperatorError::Exists(_) => {
                Self::new(StatusCode::CONFLICT, "operator_exists", err.to_string())
            }
            OperatorError::NotFound => {
                Self::new(StatusCode::NOT_FOUND, "operator_not_found", err.to_string())
            }
            OperatorError::Revoked => {
                Self::new(StatusCode::CONFLICT, "operator_revoked", err.to_string())
            }
            OperatorError::Store(err) => err.into(),
        }
    }
}

impl From<FleetError> for ApiError {
    fn from(err: FleetError) -> Self {
        let message = err.to_string();
        match err {
            FleetError::ClientNotFound => {
                Self::new(StatusCode::NOT_FOUND, "client_not_found", message)
            }
            FleetError::NotEnrolled => {
                Self::new(StatusCode::CONFLICT, "client_not_enrolled", message)
            }
            FleetError::NoAgent => Self::new(StatusCode::CONFLICT, "no_agent", message),
            FleetError::ActionNotFound => {
                Self::new(StatusCode::NOT_FOUND, "action_not_found", message)
            }
            FleetError::ActionState(_) => {
                Self::new(StatusCode::CONFLICT, "action_finished", message)
            }
            FleetError::WakeUnavailable => {
                Self::new(StatusCode::CONFLICT, "wake_unavailable", message)
            }
            FleetError::Invalid(_) => {
                Self::new(StatusCode::BAD_REQUEST, "invalid_request", message)
            }
            FleetError::Store(err) => err.into(),
        }
    }
}

/// A fresh correlation ID, or the request's when it is a reasonable token.
pub fn correlation_id(headers: &HeaderMap) -> String {
    headers
        .get("x-correlation-id")
        .and_then(|v| v.to_str().ok())
        .filter(|v| {
            (1..=128).contains(&v.len())
                && v.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b':'))
        })
        .map_or_else(|| Uuid::new_v4().to_string(), str::to_owned)
}

fn audit_store(state: &AdminState) -> crate::storage::catalog::Catalog {
    crate::storage::catalog::Catalog::new(state.store.pool().clone())
}

// ---- events ----

/// Server-sent events. With `Last-Event-ID` the stream first replays what
/// the client missed, or sends one `resync` event when that is impossible.
async fn events(
    State(state): State<AdminState>,
    headers: HeaderMap,
) -> Sse<impl Stream<Item = Result<SseEvent, Infallible>>> {
    let last = headers
        .get("last-event-id")
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let bus = state.events.clone();
    let sub = bus.subscribe(last.as_deref());
    let mut first: Vec<SseEvent> = Vec::new();
    // Every stream opens with `hello`, naming the epoch, so a client can
    // tell a restart from a reconnect.
    first.push(
        SseEvent::default()
            .event("hello")
            .data(json!({ "epoch": format!("{:08x}", bus.epoch()) }).to_string()),
    );
    if sub.resync {
        first.push(SseEvent::default().event("resync").data("reload"));
    }
    for ev in &sub.replay {
        first.push(sse_of(&bus, ev));
    }
    let closed = Box::pin(bus.closed());
    let head = futures_util::stream::iter(first.into_iter().map(Ok));
    let live = futures_util::stream::unfold(
        (sub.live, closed, bus),
        |(mut rx, mut closed, bus)| async move {
            let next = tokio::select! {
                () = &mut closed => return None,
                next = rx.recv() => next,
            };
            let event = match next {
                Ok(ev) => sse_of(&bus, &ev),
                // The receiver fell behind: the client must reload.
                Err(RecvError::Lagged(_)) => SseEvent::default().event("resync").data("reload"),
                Err(RecvError::Closed) => return None,
            };
            Some((Ok(event), (rx, closed, bus)))
        },
    );
    use futures_util::StreamExt;
    Sse::new(head.chain(live)).keep_alive(KeepAlive::default())
}

fn sse_of(bus: &EventBus, ev: &crate::events::Event) -> SseEvent {
    SseEvent::default()
        .event(ev.kind)
        .id(bus.event_id(ev))
        .json_data(ev)
        .unwrap_or_else(|_| SseEvent::default().event("error"))
}

// ---- doctor ----

async fn doctor(State(state): State<AdminState>) -> Json<crate::doctor::Report> {
    Json(crate::doctor::run(&state).await)
}

async fn doctor_bundle(State(state): State<AdminState>) -> Response {
    let _ = audit_store(&state)
        .audit(
            &access::actor(),
            "doctor.bundle",
            "service",
            "succeeded",
            &Uuid::new_v4().to_string(),
            None,
            None,
        )
        .await;
    let mut response = Json(crate::doctor::bundle(&state).await).into_response();
    response.headers_mut().insert(
        header::CONTENT_DISPOSITION,
        HeaderValue::from_static("attachment; filename=\"diskora-doctor.json\""),
    );
    response
}

// ---- operators ----

#[derive(Debug, Serialize, Deserialize)]
pub struct OperatorList {
    pub operators: Vec<access::Operator>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OperatorRequest {
    pub name: String,
    pub role: Role,
    /// RFC 3339 UTC time after which the token stops working.
    #[serde(default)]
    pub expires_at: Option<String>,
}

/// The token appears only in this response.
#[derive(Debug, Serialize, Deserialize)]
pub struct IssuedOperator {
    pub operator: access::Operator,
    pub token: String,
}

async fn list_operators(State(state): State<AdminState>) -> Result<Json<OperatorList>, ApiError> {
    Ok(Json(OperatorList {
        operators: state.operators.list().await?,
    }))
}

/// Normalizes an RFC 3339 time to the catalog's UTC format; it must be in
/// the future.
async fn future_time(state: &AdminState, at: Option<&str>) -> Result<Option<String>, ApiError> {
    let Some(at) = at else { return Ok(None) };
    let row: Option<(Option<String>, Option<i64>)> = sqlx::query_as(
        "SELECT strftime('%Y-%m-%dT%H:%M:%fZ', ?1), julianday(?1) > julianday('now')",
    )
    .bind(at)
    .fetch_optional(state.store.pool())
    .await
    .map_err(StoreError::from)?;
    match row {
        Some((Some(normalized), Some(1))) => Ok(Some(normalized)),
        Some((Some(_), _)) => Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "expires_at must be in the future",
        )),
        _ => Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "expires_at must be a time such as 2027-01-31T00:00:00Z",
        )),
    }
}

async fn create_operator(
    State(state): State<AdminState>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
    body: Result<Json<OperatorRequest>, JsonRejection>,
) -> Result<(StatusCode, Json<IssuedOperator>), ApiError> {
    let Json(request) = body.map_err(|r| {
        ApiError::new(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            format!(
                "expected {{\"name\":\"...\",\"role\":\"viewer|operator|admin\"}}: {}",
                r.body_text()
            ),
        )
    })?;
    let expires = future_time(&state, request.expires_at.as_deref()).await?;
    let (operator, token) = state
        .operators
        .create(
            &request.name,
            request.role,
            &principal.name,
            expires.as_deref(),
        )
        .await?;
    let _ = audit_store(&state)
        .audit(
            &principal.name,
            "operator.create",
            &format!("operator:{}", operator.id),
            "succeeded",
            &correlation_id(&headers),
            None,
            Some(&format!("{} as {}", operator.name, operator.role)),
        )
        .await;
    tracing::info!(operator = %operator.name, role = %operator.role, actor = %principal.name, "operator created");
    Ok((
        StatusCode::CREATED,
        Json(IssuedOperator { operator, token }),
    ))
}

async fn revoke_operator(
    State(state): State<AdminState>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<access::Operator>, ApiError> {
    let id = parse_uuid(&id, "operator")?;
    let operator = state.operators.revoke(id).await?;
    let _ = audit_store(&state)
        .audit(
            &principal.name,
            "operator.revoke",
            &format!("operator:{id}"),
            "succeeded",
            &correlation_id(&headers),
            None,
            Some(&operator.name),
        )
        .await;
    Ok(Json(operator))
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RotateRequest {
    #[serde(default)]
    pub expires_at: Option<String>,
}

async fn rotate_operator(
    State(state): State<AdminState>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Option<Json<RotateRequest>>,
) -> Result<Json<IssuedOperator>, ApiError> {
    let id = parse_uuid(&id, "operator")?;
    let request = body.map(|Json(b)| b).unwrap_or_default();
    let expires = future_time(&state, request.expires_at.as_deref()).await?;
    let (operator, token) = state.operators.rotate(id, expires.as_deref()).await?;
    let _ = audit_store(&state)
        .audit(
            &principal.name,
            "operator.rotate",
            &format!("operator:{id}"),
            "succeeded",
            &correlation_id(&headers),
            None,
            Some(&operator.name),
        )
        .await;
    Ok(Json(IssuedOperator { operator, token }))
}

fn parse_uuid(raw: &str, what: &str) -> Result<Uuid, ApiError> {
    Uuid::parse_str(raw).map_err(|_| {
        ApiError::new(
            StatusCode::BAD_REQUEST,
            "invalid_id",
            format!("{what} id must be a UUID"),
        )
    })
}

// ---- fleet ----

#[derive(Debug, Serialize, Deserialize)]
pub struct FleetList {
    pub heartbeat_seconds: u32,
    pub clients: Vec<FleetEntry>,
}

async fn fleet(State(state): State<AdminState>) -> Result<Json<FleetList>, ApiError> {
    Ok(Json(FleetList {
        heartbeat_seconds: state.fleet.settings().heartbeat_seconds,
        clients: state.fleet.fleet().await?,
    }))
}

/// The token appears only in this response.
#[derive(Debug, Serialize, Deserialize)]
pub struct AgentCredential {
    pub client_id: Uuid,
    pub token: String,
}

async fn issue_agent_credential(
    State(state): State<AdminState>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<(StatusCode, Json<AgentCredential>), ApiError> {
    let id = parse_client_id(&id)?;
    let token = state.fleet.issue_credential(id, &principal.name).await?;
    let _ = audit_store(&state)
        .audit(
            &principal.name,
            "agent.credential.issue",
            &crate::storage::client_resource(id),
            "succeeded",
            &correlation_id(&headers),
            None,
            None,
        )
        .await;
    Ok((
        StatusCode::CREATED,
        Json(AgentCredential {
            client_id: id,
            token,
        }),
    ))
}

async fn revoke_agent_credential(
    State(state): State<AdminState>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<StatusCode, ApiError> {
    let id = parse_client_id(&id)?;
    let removed = state.fleet.revoke_credential(id).await?;
    let _ = audit_store(&state)
        .audit(
            &principal.name,
            "agent.credential.revoke",
            &crate::storage::client_resource(id),
            if removed { "succeeded" } else { "refused" },
            &correlation_id(&headers),
            None,
            (!removed).then_some("no credential was issued"),
        )
        .await;
    if removed {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(ApiError::new(
            StatusCode::NOT_FOUND,
            "no_agent",
            "the client has no agent credential",
        ))
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ActionRequest {
    pub kind: ActionKind,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ActionList {
    pub actions: Vec<Action>,
}

#[derive(Debug, Deserialize)]
struct LimitQuery {
    limit: Option<i64>,
}

async fn request_action(
    State(state): State<AdminState>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Result<Json<ActionRequest>, JsonRejection>,
) -> Result<(StatusCode, Json<Action>), ApiError> {
    let id = parse_client_id(&id)?;
    let Json(request) = body.map_err(|r| {
        ApiError::new(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            format!(
                "expected {{\"kind\":\"reboot|shutdown|wake\"}}: {}",
                r.body_text()
            ),
        )
    })?;
    let correlation = correlation_id(&headers);
    let action = state
        .fleet
        .request(id, request.kind, &principal.name, &correlation)
        .await?;
    tracing::info!(client.id = %id, action = request.kind.as_str(), actor = %principal.name,
        "fleet action requested");
    Ok((StatusCode::ACCEPTED, Json(action)))
}

async fn list_actions(
    State(state): State<AdminState>,
    Path(id): Path<String>,
    Query(q): Query<LimitQuery>,
) -> Result<Json<ActionList>, ApiError> {
    let id = parse_client_id(&id)?;
    if state.store.get(id).await?.is_none() {
        return Err(StoreError::NotFound.into());
    }
    Ok(Json(ActionList {
        actions: state
            .fleet
            .actions(id, q.limit.unwrap_or(50).clamp(1, 500))
            .await?,
    }))
}

async fn cancel_action(
    State(state): State<AdminState>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<Action>, ApiError> {
    let id = parse_uuid(&id, "action")?;
    let action = state.fleet.cancel(id, &principal.name).await?;
    let _ = audit_store(&state)
        .audit(
            &principal.name,
            &format!("client.{}.cancel", action.kind.as_str()),
            &crate::storage::client_resource(action.client_id),
            "succeeded",
            &correlation_id(&headers),
            None,
            None,
        )
        .await;
    Ok(Json(action))
}

// ---- dashboard and cross-origin access ----

/// Serves the built dashboard at `/ui/` and allows the configured origins
/// (the desktop app) to call the API.
pub fn with_ui(router: Router, config: &crate::config::AdminConfig) -> Router {
    use tower_http::cors::{AllowOrigin, CorsLayer};
    use tower_http::services::{ServeDir, ServeFile};
    use tower_http::set_header::SetResponseHeaderLayer;

    let mut router = router;
    if let Some(dir) = &config.ui_dir {
        let ui = ServeDir::new(dir).fallback(ServeFile::new(dir.join("index.html")));
        let ui = Router::new()
            .fallback_service(ui)
            .layer(SetResponseHeaderLayer::overriding(
                header::CONTENT_SECURITY_POLICY,
                HeaderValue::from_static(
                    "default-src 'self'; connect-src 'self'; img-src 'self' data:; \
                 style-src 'self'; script-src 'self'; frame-ancestors 'none'; \
                 base-uri 'none'; form-action 'none'",
                ),
            ));
        router = router
            .route(
                "/",
                get(|| async { axum::response::Redirect::temporary("/ui/") }),
            )
            .route(
                "/ui",
                get(|| async { axum::response::Redirect::permanent("/ui/") }),
            )
            .nest_service("/ui/", ui);
    }
    let router = router
        .layer(SetResponseHeaderLayer::overriding(
            header::X_CONTENT_TYPE_OPTIONS,
            HeaderValue::from_static("nosniff"),
        ))
        .layer(SetResponseHeaderLayer::overriding(
            header::REFERRER_POLICY,
            HeaderValue::from_static("no-referrer"),
        ));
    if config.allowed_origins.is_empty() {
        return router;
    }
    let origins: Vec<HeaderValue> = config
        .allowed_origins
        .iter()
        .filter_map(|o| HeaderValue::from_str(o).ok())
        .collect();
    router.layer(
        CorsLayer::new()
            .allow_origin(AllowOrigin::list(origins))
            .allow_methods([
                axum::http::Method::GET,
                axum::http::Method::POST,
                axum::http::Method::PUT,
                axum::http::Method::DELETE,
            ])
            .allow_headers([
                header::AUTHORIZATION,
                header::CONTENT_TYPE,
                axum::http::HeaderName::from_static("idempotency-key"),
                axum::http::HeaderName::from_static("x-correlation-id"),
                axum::http::HeaderName::from_static("last-event-id"),
            ])
            .expose_headers([
                axum::http::HeaderName::from_static("x-correlation-id"),
                axum::http::HeaderName::from_static("idempotent-replayed"),
            ])
            .max_age(std::time::Duration::from_secs(600)),
    )
}

/// Non-secret configuration facts for diagnostic bundles: modes, addresses
/// and limits, never file contents.
pub fn config_summary(config: &crate::config::ServerConfig) -> serde_json::Value {
    json!({
        "admin": {
            "listen": config.admin.listen.to_string(),
            "ui": config.admin.ui_dir.is_some(),
            "allowed_origins": config.admin.allowed_origins,
        },
        "boot": {
            "mode": config.boot.mode.as_str(),
            "interface": config.boot.interface,
            "subnet": config.boot.subnet.map(|s| s.to_string()),
            "boot_address": config.boot.boot_address.map(|a| a.to_string()),
            "http_port": config.boot.http_port,
        },
        "diagnostic_profile": config.profiles.linux_diagnostic.is_some(),
        "storage": config.storage.as_ref().map(|s| json!({
            "portal": s.portal.to_string(),
            "initiator_prefix": s.initiator_prefix.to_string(),
            "max_data_percent": s.max_data_percent,
            "max_metadata_percent": s.max_metadata_percent,
            "snapshot_retention": s.snapshot_retention,
            "job_workers": s.job_workers,
        })),
        "agents": config.agents.as_ref().map(|a| json!({
            "listen": a.listen.to_string(),
            "heartbeat_seconds": a.heartbeat_seconds,
            "action_ttl_seconds": a.action_ttl_seconds,
        })),
    })
}

// ---- alerts and backups ----

#[derive(Debug, Serialize, Deserialize)]
pub struct AlertList {
    pub alerts: Vec<crate::alerts::Alert>,
}

#[derive(Debug, Deserialize)]
struct AlertQuery {
    #[serde(default)]
    all: bool,
}

async fn list_alerts(
    State(state): State<AdminState>,
    Query(q): Query<AlertQuery>,
) -> Result<Json<AlertList>, ApiError> {
    Ok(Json(AlertList {
        alerts: state.alerts.list(!q.all).await?,
    }))
}

async fn ack_alert(
    State(state): State<AdminState>,
    Extension(principal): Extension<Principal>,
    Path(id): Path<String>,
) -> Result<Json<crate::alerts::Alert>, ApiError> {
    let id = parse_uuid(&id, "alert")?;
    let alert = state
        .alerts
        .acknowledge(id, &principal.name)
        .await
        .map_err(|e| match e {
            crate::alerts::AlertError::NotFound => {
                ApiError::new(StatusCode::NOT_FOUND, "alert_not_found", "alert not found")
            }
            crate::alerts::AlertError::Store(s) => s.into(),
        })?;
    let _ = audit_store(&state)
        .audit(
            &principal.name,
            "alert.acknowledge",
            &format!("alert:{id}"),
            "succeeded",
            &Uuid::new_v4().to_string(),
            None,
            Some(&alert.key),
        )
        .await;
    Ok(Json(alert))
}

#[derive(Debug, Serialize, Deserialize)]
pub struct BackupList {
    /// `backup.dir`, when backups are configured.
    pub dir: Option<String>,
    pub max_age_hours: Option<u32>,
    pub backups: Vec<crate::storage::backup::BackupRecord>,
}

async fn list_backups(State(state): State<AdminState>) -> Result<Json<BackupList>, ApiError> {
    Ok(Json(BackupList {
        dir: state.backup.as_ref().map(|b| b.dir.display().to_string()),
        max_age_hours: state.backup.as_ref().map(|b| b.max_age_hours),
        backups: crate::storage::backup::list(state.store.pool()).await?,
    }))
}
