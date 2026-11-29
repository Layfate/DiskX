//! Who may call which admin route.
//!
//! Every request to `/api/v1` is made by a [`Principal`]: the bootstrap token
//! from the restricted token file (always `admin`), or an operator token
//! created through the API. Operator tokens are random, shown once, and
//! stored only as a SHA-256 digest.
//!
//! [`required_role`] is an explicit table of every admin route. A route that
//! is missing from it is refused for everyone (`403 policy_missing`), so a
//! new route cannot become reachable by accident.

use std::fmt;

use axum::http::Method;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sqlx::sqlite::SqliteRow;
use sqlx::{Row, SqlitePool};
use uuid::Uuid;

use crate::db::StoreError;

pub const OPERATOR_TOKEN_PREFIX: &str = "dsko_";
pub const AGENT_TOKEN_PREFIX: &str = "dska_";
pub const BOOTSTRAP_NAME: &str = "bootstrap";

/// Ordered: each role can do everything the roles below it can.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    /// Reads everything except operator accounts and diagnostic bundles.
    Viewer,
    /// Enrolls, assigns, boots, updates, resets and runs fleet actions.
    Operator,
    /// Manages operators and agent credentials, and runs storage recovery.
    Admin,
}

impl Role {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Viewer => "viewer",
            Self::Operator => "operator",
            Self::Admin => "admin",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "viewer" => Some(Self::Viewer),
            "operator" => Some(Self::Operator),
            "admin" => Some(Self::Admin),
            _ => None,
        }
    }
}

impl fmt::Display for Role {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The caller of an admin request, as resolved by the auth middleware.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Principal {
    /// Recorded as the actor in jobs and the audit log.
    pub name: String,
    pub role: Role,
    /// `None` for the bootstrap token.
    pub operator_id: Option<Uuid>,
}

impl Principal {
    pub fn bootstrap() -> Self {
        Self {
            name: BOOTSTRAP_NAME.to_owned(),
            role: Role::Admin,
            operator_id: None,
        }
    }
}

tokio::task_local! {
    static ACTOR: String;
}

/// Runs `fut` with `name` as the actor that [`actor`] reports. The auth
/// middleware wraps every authenticated request in this.
pub async fn with_actor<F: std::future::Future>(name: String, fut: F) -> F::Output {
    ACTOR.scope(name, fut).await
}

/// The authenticated caller of the current request. Outside a request (job
/// workers, boot listener) callers pass their own actor name instead.
pub fn actor() -> String {
    ACTOR
        .try_with(Clone::clone)
        .unwrap_or_else(|_| "unattributed".to_owned())
}

/// Every admin API route under `/api/v1`, with the role it needs. This is
/// the stable API surface: `docs/api/v1.md` lists the same table, and
/// `tests/api_surface.rs` keeps the two, and the router, in step. `GET`
/// also allows `HEAD`.
pub const POLICY: &[(&str, &str, Role)] = &[
    // Service and identity.
    ("GET", "/health", Role::Viewer),
    ("GET", "/whoami", Role::Viewer),
    ("GET", "/events", Role::Viewer),
    ("GET", "/doctor", Role::Viewer),
    ("GET", "/doctor/bundle", Role::Operator),
    ("GET", "/operators", Role::Admin),
    ("POST", "/operators", Role::Admin),
    ("POST", "/operators/{id}/revoke", Role::Admin),
    ("POST", "/operators/{id}/rotate", Role::Admin),
    // Clients.
    ("GET", "/clients", Role::Viewer),
    ("GET", "/clients/{id}/session", Role::Viewer),
    ("GET", "/clients/{id}/snapshots", Role::Viewer),
    ("GET", "/clients/{id}/games", Role::Viewer),
    ("GET", "/clients/{id}/actions", Role::Viewer),
    ("POST", "/clients/{id}/enroll", Role::Operator),
    ("POST", "/clients/{id}/reset", Role::Operator),
    ("POST", "/clients/{id}/snapshots", Role::Operator),
    ("POST", "/clients/{id}/restore", Role::Operator),
    ("POST", "/clients/{id}/promote", Role::Operator),
    ("POST", "/clients/{id}/games/{game}/reset", Role::Operator),
    ("POST", "/clients/{id}/games/{game}/promote", Role::Operator),
    ("POST", "/clients/{id}/actions", Role::Operator),
    ("POST", "/actions/{id}/cancel", Role::Operator),
    ("PUT", "/clients/{id}/assignment", Role::Operator),
    ("PUT", "/clients/{id}/games/{game}", Role::Operator),
    ("DELETE", "/clients/{id}/games/{game}", Role::Operator),
    (
        "DELETE",
        "/clients/{id}/snapshots/{snapshot}",
        Role::Operator,
    ),
    ("POST", "/clients/{id}/agent-credential", Role::Admin),
    ("DELETE", "/clients/{id}/agent-credential", Role::Admin),
    ("GET", "/fleet", Role::Viewer),
    ("GET", "/alerts", Role::Viewer),
    ("POST", "/alerts/{id}/ack", Role::Operator),
    ("GET", "/backups", Role::Viewer),
    ("POST", "/backups", Role::Admin),
    // Images.
    ("GET", "/images", Role::Viewer),
    ("GET", "/images/{image}", Role::Viewer),
    ("POST", "/images", Role::Operator),
    ("POST", "/images/import", Role::Operator),
    ("POST", "/images/{image}/publish", Role::Operator),
    ("POST", "/images/{image}/rollback", Role::Operator),
    ("POST", "/images/{image}/update", Role::Operator),
    (
        "POST",
        "/images/{image}/versions/{number}/retire",
        Role::Operator,
    ),
    (
        "POST",
        "/images/{image}/versions/{number}/export",
        Role::Operator,
    ),
    // Storage.
    ("GET", "/storage", Role::Viewer),
    ("GET", "/storage/orphans", Role::Viewer),
    ("GET", "/storage/metrics", Role::Viewer),
    ("GET", "/storage/cache", Role::Viewer),
    ("GET", "/sessions", Role::Viewer),
    ("POST", "/storage/reconcile", Role::Admin),
    ("POST", "/storage/cache/attach", Role::Admin),
    ("POST", "/storage/cache/detach", Role::Admin),
    ("POST", "/sessions/{id}/recover", Role::Admin),
    ("POST", "/game-disks/{id}/recover", Role::Admin),
    // Jobs and audit.
    ("GET", "/jobs", Role::Viewer),
    ("GET", "/jobs/{id}", Role::Viewer),
    ("GET", "/audit", Role::Viewer),
    ("POST", "/jobs/{id}/cancel", Role::Operator),
];

/// The role a route needs. `route` is the matched path pattern under
/// `/api/v1`, for example `/clients/{id}/reset`. `None`: the route has no
/// policy and is refused.
pub fn required_role(method: &Method, route: &str) -> Option<Role> {
    let method = if method == Method::HEAD {
        "GET"
    } else {
        method.as_str()
    };
    POLICY
        .iter()
        .find(|(m, r, _)| *m == method && *r == route)
        .map(|(_, _, role)| *role)
}

/// Lowercase hex SHA-256 of a presented token.
pub fn token_digest(token: &str) -> String {
    let digest = Sha256::digest(token.as_bytes());
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

/// `<prefix><64 hex digits>` from 32 random bytes.
pub fn new_token(prefix: &str) -> String {
    let mut bytes = [0u8; 32];
    getrandom::getrandom(&mut bytes).expect("system random source");
    let mut out = String::with_capacity(prefix.len() + 64);
    out.push_str(prefix);
    for b in bytes {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

/// A token string has the right shape for `prefix`. Checked before any
/// catalog lookup.
pub fn well_formed(token: &str, prefix: &str) -> bool {
    token
        .strip_prefix(prefix)
        .is_some_and(|rest| rest.len() == 64 && rest.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// Operator names: 1 to 64 of `a-z 0-9 . _ -`, and not `bootstrap`.
pub fn valid_operator_name(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && name != BOOTSTRAP_NAME
        && name.bytes().all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'-')
        })
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Operator {
    pub id: Uuid,
    pub name: String,
    pub role: Role,
    pub created_at: String,
    pub created_by: String,
    pub expires_at: Option<String>,
    pub revoked_at: Option<String>,
}

const OPERATOR_COLUMNS: &str = "id, name, role, created_at, created_by, expires_at, revoked_at";

fn operator_from_row(row: &SqliteRow) -> Result<Operator, StoreError> {
    let id: String = row.try_get("id")?;
    let role: String = row.try_get("role")?;
    Ok(Operator {
        id: id
            .parse()
            .map_err(|_| StoreError::Corrupt(format!("invalid operator id {id:?}")))?,
        name: row.try_get("name")?,
        role: Role::parse(&role)
            .ok_or_else(|| StoreError::Corrupt(format!("unknown role {role:?}")))?,
        created_at: row.try_get("created_at")?,
        created_by: row.try_get("created_by")?,
        expires_at: row.try_get("expires_at")?,
        revoked_at: row.try_get("revoked_at")?,
    })
}

#[derive(Debug, thiserror::Error)]
pub enum OperatorError {
    #[error("operator name must be 1-64 of a-z, 0-9, '.', '_', '-' and not \"bootstrap\"")]
    InvalidName,
    #[error("an operator named {0:?} already exists")]
    Exists(String),
    #[error("operator not found")]
    NotFound,
    #[error("operator is revoked")]
    Revoked,
    #[error(transparent)]
    Store(#[from] StoreError),
}

/// Operator accounts on the catalog pool.
#[derive(Clone)]
pub struct OperatorStore {
    pool: SqlitePool,
}

impl OperatorStore {
    pub fn new(pool: SqlitePool) -> Self {
        Self { pool }
    }

    /// Creates an operator and returns it with its token, which is not
    /// stored and cannot be shown again.
    pub async fn create(
        &self,
        name: &str,
        role: Role,
        created_by: &str,
        expires_at: Option<&str>,
    ) -> Result<(Operator, String), OperatorError> {
        if !valid_operator_name(name) {
            return Err(OperatorError::InvalidName);
        }
        let token = new_token(OPERATOR_TOKEN_PREFIX);
        let inserted = sqlx::query(sqlx::AssertSqlSafe(format!(
            "INSERT INTO operators (id, name, role, token_hash, created_by, expires_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6) RETURNING {OPERATOR_COLUMNS}"
        )))
        .bind(Uuid::new_v4().to_string())
        .bind(name)
        .bind(role.as_str())
        .bind(token_digest(&token))
        .bind(created_by)
        .bind(expires_at)
        .fetch_one(&self.pool)
        .await;
        match inserted {
            Ok(row) => Ok((operator_from_row(&row)?, token)),
            Err(sqlx::Error::Database(db)) if db.is_unique_violation() => {
                Err(OperatorError::Exists(name.to_owned()))
            }
            Err(err) => Err(OperatorError::Store(err.into())),
        }
    }

    pub async fn list(&self) -> Result<Vec<Operator>, StoreError> {
        let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT {OPERATOR_COLUMNS} FROM operators ORDER BY name"
        )))
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(operator_from_row).collect()
    }

    pub async fn get(&self, id: Uuid) -> Result<Option<Operator>, StoreError> {
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT {OPERATOR_COLUMNS} FROM operators WHERE id = ?1"
        )))
        .bind(id.to_string())
        .fetch_optional(&self.pool)
        .await?;
        row.as_ref().map(operator_from_row).transpose()
    }

    /// Revoking is final. Repeating it keeps the first revocation time.
    pub async fn revoke(&self, id: Uuid) -> Result<Operator, OperatorError> {
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE operators SET revoked_at = coalesce(revoked_at, {}) WHERE id = ?1 \
             RETURNING {OPERATOR_COLUMNS}",
            crate::storage::catalog::NOW
        )))
        .bind(id.to_string())
        .fetch_optional(&self.pool)
        .await
        .map_err(StoreError::from)?;
        row.as_ref()
            .map(operator_from_row)
            .transpose()?
            .ok_or(OperatorError::NotFound)
    }

    /// Replaces an operator's token. The old token stops working at once.
    pub async fn rotate(
        &self,
        id: Uuid,
        expires_at: Option<&str>,
    ) -> Result<(Operator, String), OperatorError> {
        let current = self.get(id).await?.ok_or(OperatorError::NotFound)?;
        if current.revoked_at.is_some() {
            return Err(OperatorError::Revoked);
        }
        let token = new_token(OPERATOR_TOKEN_PREFIX);
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE operators SET token_hash = ?2, expires_at = ?3 \
             WHERE id = ?1 AND revoked_at IS NULL RETURNING {OPERATOR_COLUMNS}"
        )))
        .bind(id.to_string())
        .bind(token_digest(&token))
        .bind(expires_at)
        .fetch_optional(&self.pool)
        .await
        .map_err(StoreError::from)?;
        let operator = row
            .as_ref()
            .map(operator_from_row)
            .transpose()?
            .ok_or(OperatorError::Revoked)?;
        Ok((operator, token))
    }

    /// The live operator holding `token`: not revoked and not expired.
    pub async fn authenticate(&self, token: &str) -> Result<Option<Principal>, StoreError> {
        if !well_formed(token, OPERATOR_TOKEN_PREFIX) {
            return Ok(None);
        }
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT {OPERATOR_COLUMNS} FROM operators \
             WHERE token_hash = ?1 AND revoked_at IS NULL \
               AND (expires_at IS NULL OR expires_at > {})",
            crate::storage::catalog::NOW
        )))
        .bind(token_digest(token))
        .fetch_optional(&self.pool)
        .await?;
        Ok(row
            .as_ref()
            .map(operator_from_row)
            .transpose()?
            .map(|op| Principal {
                name: op.name,
                role: op.role,
                operator_id: Some(op.id),
            }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roles_are_ordered() {
        assert!(Role::Admin > Role::Operator);
        assert!(Role::Operator > Role::Viewer);
    }

    #[test]
    fn unknown_routes_have_no_policy() {
        assert_eq!(required_role(&Method::GET, "/nope"), None);
        assert_eq!(required_role(&Method::DELETE, "/clients"), None);
        assert_eq!(required_role(&Method::PATCH, "/clients/{id}/enroll"), None);
    }

    #[test]
    fn reads_are_viewer_and_recovery_is_admin() {
        assert_eq!(required_role(&Method::GET, "/clients"), Some(Role::Viewer));
        assert_eq!(
            required_role(&Method::POST, "/clients/{id}/reset"),
            Some(Role::Operator)
        );
        assert_eq!(
            required_role(&Method::POST, "/storage/reconcile"),
            Some(Role::Admin)
        );
        assert_eq!(required_role(&Method::GET, "/operators"), Some(Role::Admin));
        assert_eq!(
            required_role(&Method::GET, "/doctor/bundle"),
            Some(Role::Operator)
        );
    }

    #[test]
    fn tokens_are_well_formed_and_hashed() {
        let token = new_token(OPERATOR_TOKEN_PREFIX);
        assert!(well_formed(&token, OPERATOR_TOKEN_PREFIX));
        assert!(!well_formed(&token, AGENT_TOKEN_PREFIX));
        assert!(!well_formed("dsko_short", OPERATOR_TOKEN_PREFIX));
        assert_eq!(token_digest(&token).len(), 64);
        assert_ne!(token, new_token(OPERATOR_TOKEN_PREFIX));
    }

    #[test]
    fn operator_names() {
        assert!(valid_operator_name("alice.ops-1"));
        assert!(!valid_operator_name("bootstrap"));
        assert!(!valid_operator_name("Alice"));
        assert!(!valid_operator_name(""));
        assert!(!valid_operator_name(&"a".repeat(65)));
    }
}
