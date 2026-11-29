//! Agent listener: client agents report and collect their actions here.
//!
//! Separate from the admin listener. Every route needs an agent token, which
//! identifies exactly one enrolled client; an agent can neither see nor
//! complete another client's actions.

use std::net::SocketAddr;
use std::sync::Arc;

use axum::extract::rejection::JsonRejection;
use axum::extract::{ConnectInfo, DefaultBodyLimit, Path, Request, State};
use axum::http::{header, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Extension, Json, Router};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::api::ApiError;
use crate::fleet::{Action, FleetService, HeartbeatReply, Outcome, Report};

const MAX_AGENT_BODY: usize = 8 * 1024;

/// The client an authenticated agent acts for.
#[derive(Debug, Clone, Copy)]
pub struct AgentClient(pub Uuid);

pub fn agent_router(fleet: Arc<FleetService>) -> Router {
    Router::new()
        .route("/agent/v1/heartbeat", post(heartbeat))
        .route("/agent/v1/actions/{id}/result", post(result))
        .route_layer(middleware::from_fn_with_state(fleet.clone(), authenticate))
        .layer(DefaultBodyLimit::max(MAX_AGENT_BODY))
        .with_state(fleet)
        .layer(middleware::from_fn_with_state(
            // Ten requests per second per address, bursts of twenty.
            Arc::new(crate::limits::Limiter::new(10.0, 20)),
            crate::limits::per_peer,
        ))
        .layer(tower_http::timeout::TimeoutLayer::with_status_code(
            axum::http::StatusCode::REQUEST_TIMEOUT,
            std::time::Duration::from_secs(15),
        ))
}

async fn authenticate(
    State(fleet): State<Arc<FleetService>>,
    mut request: Request,
    next: Next,
) -> Response {
    let token = request
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(str::to_owned);
    let client = match token {
        Some(token) => fleet.authenticate(&token).await,
        None => Ok(None),
    };
    match client {
        Ok(Some(id)) => {
            request.extensions_mut().insert(AgentClient(id));
            next.run(request).await
        }
        Ok(None) => {
            tracing::warn!(path = %request.uri().path(), "rejected agent request without a valid token");
            ApiError::new(
                StatusCode::UNAUTHORIZED,
                "unauthorized",
                "a valid agent token is required",
            )
            .into_response()
        }
        Err(err) => ApiError::from(err).into_response(),
    }
}

async fn heartbeat(
    State(fleet): State<Arc<FleetService>>,
    Extension(AgentClient(client)): Extension<AgentClient>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    body: Result<Json<Report>, JsonRejection>,
) -> Result<Json<HeartbeatReply>, ApiError> {
    let Json(report) = body.map_err(|r| {
        ApiError::new(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            format!("expected an agent report: {}", r.body_text()),
        )
    })?;
    Ok(Json(fleet.heartbeat(client, peer, &report).await?))
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResultRequest {
    pub outcome: Outcome,
    #[serde(default)]
    pub detail: Option<String>,
}

async fn result(
    State(fleet): State<Arc<FleetService>>,
    Extension(AgentClient(client)): Extension<AgentClient>,
    Path(id): Path<String>,
    body: Result<Json<ResultRequest>, JsonRejection>,
) -> Result<Json<Action>, ApiError> {
    let id = Uuid::parse_str(&id).map_err(|_| {
        ApiError::new(
            StatusCode::BAD_REQUEST,
            "invalid_id",
            "action id must be a UUID",
        )
    })?;
    let Json(request) = body.map_err(|r| {
        ApiError::new(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            format!(
                "expected {{\"outcome\":\"succeeded|failed\"}}: {}",
                r.body_text()
            ),
        )
    })?;
    Ok(Json(
        fleet
            .complete(client, id, request.outcome, request.detail.as_deref())
            .await?,
    ))
}
