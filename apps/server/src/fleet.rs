//! Optional client agents and authorized fleet actions.
//!
//! An agent holds a credential issued for exactly one enrolled client. It
//! reports what it observes (hostname, OS, uptime, the disk it booted from)
//! and collects the actions queued for its client. `reboot` and `shutdown`
//! are carried out by the agent; `wake` is a Wake-on-LAN packet the server
//! sends on the boot segment. Every action is requested by an operator,
//! recorded with its actor and correlation ID, and expires if no agent
//! collects it in time.
//!
//! Observed runtime is kept apart from desired state: a missing heartbeat
//! says nothing about whether a client's storage is still attached.

use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use sqlx::sqlite::SqliteRow;
use sqlx::{Row, SqlitePool};
use uuid::Uuid;

use crate::access::{new_token, token_digest, well_formed, AGENT_TOKEN_PREFIX};
use crate::db::{ClientState, ClientStore, StoreError};
use crate::events::EventBus;
use crate::mac::MacAddress;
use crate::storage::catalog::{Catalog, NOW};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ActionKind {
    Reboot,
    Shutdown,
    Wake,
}

impl ActionKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Reboot => "reboot",
            Self::Shutdown => "shutdown",
            Self::Wake => "wake",
        }
    }

    fn from_db(s: &str) -> Result<Self, StoreError> {
        match s {
            "reboot" => Ok(Self::Reboot),
            "shutdown" => Ok(Self::Shutdown),
            "wake" => Ok(Self::Wake),
            other => Err(StoreError::Corrupt(format!("unknown action {other:?}"))),
        }
    }

    /// Carried out by the client's agent rather than the server.
    pub const fn needs_agent(self) -> bool {
        matches!(self, Self::Reboot | Self::Shutdown)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Action {
    pub id: Uuid,
    pub client_id: Uuid,
    pub kind: ActionKind,
    /// `queued`, `delivered`, `succeeded`, `failed`, `cancelled` or `expired`.
    pub state: String,
    pub requested_by: String,
    pub correlation_id: String,
    pub created_at: String,
    pub expires_at: String,
    pub delivered_at: Option<String>,
    pub finished_at: Option<String>,
    pub detail: Option<String>,
}

const ACTION_COLUMNS: &str = "id, client_id, kind, state, requested_by, correlation_id, \
     created_at, expires_at, delivered_at, finished_at, detail";

fn uuid_of(row: &SqliteRow, col: &str) -> Result<Uuid, StoreError> {
    let s: String = row.try_get(col)?;
    s.parse()
        .map_err(|_| StoreError::Corrupt(format!("invalid {col} {s:?}")))
}

fn action_from_row(row: &SqliteRow) -> Result<Action, StoreError> {
    Ok(Action {
        id: uuid_of(row, "id")?,
        client_id: uuid_of(row, "client_id")?,
        kind: ActionKind::from_db(&row.try_get::<String, _>("kind")?)?,
        state: row.try_get("state")?,
        requested_by: row.try_get("requested_by")?,
        correlation_id: row.try_get("correlation_id")?,
        created_at: row.try_get("created_at")?,
        expires_at: row.try_get("expires_at")?,
        delivered_at: row.try_get("delivered_at")?,
        finished_at: row.try_get("finished_at")?,
        detail: row.try_get("detail")?,
    })
}

/// What an agent reports on each heartbeat.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Report {
    pub hostname: String,
    pub os: String,
    pub os_version: String,
    pub agent_version: String,
    pub uptime_seconds: u64,
    /// How the agent sees the disk the OS runs from, e.g. `iscsi` or `local`.
    #[serde(default)]
    pub system_disk: Option<String>,
}

const MAX_FIELD: usize = 128;

impl Report {
    fn check(&self) -> Result<(), FleetError> {
        let fields = [
            ("hostname", Some(&self.hostname)),
            ("os", Some(&self.os)),
            ("os_version", Some(&self.os_version)),
            ("agent_version", Some(&self.agent_version)),
            ("system_disk", self.system_disk.as_ref()),
        ];
        for (name, value) in fields {
            if let Some(v) = value {
                if v.len() > MAX_FIELD || v.chars().any(char::is_control) {
                    return Err(FleetError::Invalid(format!(
                        "{name} must be at most {MAX_FIELD} printable characters"
                    )));
                }
            }
        }
        if self.uptime_seconds > i64::MAX as u64 {
            return Err(FleetError::Invalid("uptime_seconds is out of range".into()));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Runtime {
    pub last_seen_at: String,
    pub peer: String,
    pub hostname: String,
    pub os: String,
    pub os_version: String,
    pub agent_version: String,
    pub uptime_seconds: i64,
    pub system_disk: Option<String>,
}

/// One client's agent and observed runtime.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FleetEntry {
    pub client_id: Uuid,
    pub mac: MacAddress,
    pub enrolled: bool,
    /// When the current agent credential was issued, if there is one.
    pub agent_credential_issued_at: Option<String>,
    pub runtime: Option<Runtime>,
    /// A heartbeat arrived within three heartbeat intervals.
    pub online: bool,
}

/// What the agent is told after a heartbeat.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HeartbeatReply {
    pub client_id: Uuid,
    pub heartbeat_seconds: u32,
    pub actions: Vec<Action>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Outcome {
    Succeeded,
    Failed,
}

#[derive(Debug, thiserror::Error)]
pub enum FleetError {
    #[error("client not found")]
    ClientNotFound,
    #[error("client must be enrolled")]
    NotEnrolled,
    #[error("client has no agent credential; issue one first")]
    NoAgent,
    #[error("action not found")]
    ActionNotFound,
    #[error("action is {0} and cannot change")]
    ActionState(String),
    #[error("Wake-on-LAN needs an enabled boot segment")]
    WakeUnavailable,
    #[error("{0}")]
    Invalid(String),
    #[error(transparent)]
    Store(#[from] StoreError),
}

impl From<sqlx::Error> for FleetError {
    fn from(err: sqlx::Error) -> Self {
        Self::Store(err.into())
    }
}

/// Sends Wake-on-LAN magic packets.
pub trait WakeSender: Send + Sync {
    fn send(&self, mac: MacAddress) -> std::io::Result<()>;
}

/// `FF×6` followed by the MAC sixteen times.
pub fn magic_packet(mac: MacAddress) -> [u8; 102] {
    let mut packet = [0xffu8; 102];
    let bytes = mac.octets();
    for i in 0..16 {
        packet[6 + i * 6..12 + i * 6].copy_from_slice(&bytes);
    }
    packet
}

/// UDP broadcast to port 9 of the boot subnet, from the boot address.
pub struct UdpWake {
    pub from: Ipv4Addr,
    pub broadcast: Ipv4Addr,
}

impl WakeSender for UdpWake {
    fn send(&self, mac: MacAddress) -> std::io::Result<()> {
        let socket = std::net::UdpSocket::bind(SocketAddrV4::new(self.from, 0))?;
        socket.set_broadcast(true)?;
        socket.send_to(&magic_packet(mac), SocketAddrV4::new(self.broadcast, 9))?;
        Ok(())
    }
}

/// Sends on several segments; succeeds if any send does.
pub struct MultiWake(pub Vec<UdpWake>);

impl WakeSender for MultiWake {
    fn send(&self, mac: MacAddress) -> std::io::Result<()> {
        let mut last = None;
        let mut sent = false;
        for wake in &self.0 {
            match wake.send(mac) {
                Ok(()) => sent = true,
                Err(err) => last = Some(err),
            }
        }
        match (sent, last) {
            (true, _) | (false, None) => Ok(()),
            (false, Some(err)) => Err(err),
        }
    }
}

#[derive(Debug, Clone)]
pub struct FleetSettings {
    pub heartbeat_seconds: u32,
    pub action_ttl_seconds: u32,
}

impl Default for FleetSettings {
    fn default() -> Self {
        Self {
            heartbeat_seconds: 30,
            action_ttl_seconds: 600,
        }
    }
}

pub struct FleetService {
    pool: SqlitePool,
    clients: ClientStore,
    audit: Catalog,
    events: Arc<EventBus>,
    settings: FleetSettings,
    wake: Option<Box<dyn WakeSender>>,
}

impl FleetService {
    pub fn new(
        clients: ClientStore,
        events: Arc<EventBus>,
        settings: FleetSettings,
        wake: Option<Box<dyn WakeSender>>,
    ) -> Arc<Self> {
        let pool = clients.pool().clone();
        Arc::new(Self {
            audit: Catalog::new(pool.clone()),
            pool,
            clients,
            events,
            settings,
            wake,
        })
    }

    pub fn settings(&self) -> &FleetSettings {
        &self.settings
    }

    async fn enrolled(&self, client_id: Uuid) -> Result<MacAddress, FleetError> {
        let client = self
            .clients
            .get(client_id)
            .await?
            .ok_or(FleetError::ClientNotFound)?;
        if client.state != ClientState::Enrolled {
            return Err(FleetError::NotEnrolled);
        }
        Ok(client.mac)
    }

    /// Issues (or replaces) the agent credential of an enrolled client. The
    /// token is returned once and only its digest is stored.
    pub async fn issue_credential(&self, client_id: Uuid, by: &str) -> Result<String, FleetError> {
        self.enrolled(client_id).await?;
        let token = new_token(AGENT_TOKEN_PREFIX);
        sqlx::query(
            "INSERT INTO agent_credentials (client_id, token_hash, issued_by) VALUES (?1, ?2, ?3) \
             ON CONFLICT (client_id) DO UPDATE SET token_hash = excluded.token_hash, \
               issued_by = excluded.issued_by, \
               issued_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')",
        )
        .bind(client_id.to_string())
        .bind(token_digest(&token))
        .bind(by)
        .execute(&self.pool)
        .await?;
        Ok(token)
    }

    /// Returns whether a credential was removed.
    pub async fn revoke_credential(&self, client_id: Uuid) -> Result<bool, FleetError> {
        let done = sqlx::query("DELETE FROM agent_credentials WHERE client_id = ?1")
            .bind(client_id.to_string())
            .execute(&self.pool)
            .await?;
        Ok(done.rows_affected() > 0)
    }

    /// The enrolled client an agent token belongs to.
    pub async fn authenticate(&self, token: &str) -> Result<Option<Uuid>, StoreError> {
        if !well_formed(token, AGENT_TOKEN_PREFIX) {
            return Ok(None);
        }
        let row = sqlx::query(
            "SELECT a.client_id FROM agent_credentials a JOIN clients c ON c.id = a.client_id \
             WHERE a.token_hash = ?1 AND c.state = 'enrolled'",
        )
        .bind(token_digest(token))
        .fetch_optional(&self.pool)
        .await?;
        row.map(|r| uuid_of(&r, "client_id")).transpose()
    }

    /// Records a heartbeat and hands over the client's queued actions.
    pub async fn heartbeat(
        &self,
        client_id: Uuid,
        peer: SocketAddr,
        report: &Report,
    ) -> Result<HeartbeatReply, FleetError> {
        report.check()?;
        self.expire().await?;
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let was_online: Option<i64> = sqlx::query_scalar(
            "SELECT (julianday('now') - julianday(last_seen_at)) * 86400 < ?2 \
             FROM client_runtime WHERE client_id = ?1",
        )
        .bind(client_id.to_string())
        .bind(i64::from(self.settings.heartbeat_seconds) * 3)
        .fetch_optional(&mut *tx)
        .await?;
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "INSERT INTO client_runtime (client_id, last_seen_at, peer, hostname, os, os_version, \
                                         agent_version, uptime_seconds, system_disk) \
             VALUES (?1, {NOW}, ?2, ?3, ?4, ?5, ?6, ?7, ?8) \
             ON CONFLICT (client_id) DO UPDATE SET last_seen_at = excluded.last_seen_at, \
               peer = excluded.peer, hostname = excluded.hostname, os = excluded.os, \
               os_version = excluded.os_version, agent_version = excluded.agent_version, \
               uptime_seconds = excluded.uptime_seconds, system_disk = excluded.system_disk"
        )))
        .bind(client_id.to_string())
        .bind(peer.ip().to_string())
        .bind(&report.hostname)
        .bind(&report.os)
        .bind(&report.os_version)
        .bind(&report.agent_version)
        .bind(report.uptime_seconds as i64)
        .bind(report.system_disk.as_deref())
        .execute(&mut *tx)
        .await?;
        let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE client_actions SET state = 'delivered', delivered_at = {NOW} \
             WHERE client_id = ?1 AND state = 'queued' RETURNING {ACTION_COLUMNS}"
        )))
        .bind(client_id.to_string())
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        let mut actions = rows
            .iter()
            .map(action_from_row)
            .collect::<Result<Vec<_>, _>>()?;
        actions.sort_by(|a, b| a.created_at.cmp(&b.created_at));
        if was_online != Some(1) {
            self.events
                .publish("agent", client_id, "online", Some(report.hostname.clone()));
        }
        for action in &actions {
            self.events.publish(
                "action",
                action.id,
                "delivered",
                Some(action.kind.as_str().into()),
            );
        }
        Ok(HeartbeatReply {
            client_id,
            heartbeat_seconds: self.settings.heartbeat_seconds,
            actions,
        })
    }

    /// An agent reports how a delivered action went. Only the client's own
    /// delivered actions can be completed.
    pub async fn complete(
        &self,
        client_id: Uuid,
        action_id: Uuid,
        outcome: Outcome,
        detail: Option<&str>,
    ) -> Result<Action, FleetError> {
        if detail.is_some_and(|d| d.len() > 512 || d.chars().any(char::is_control)) {
            return Err(FleetError::Invalid(
                "detail must be at most 512 printable characters".into(),
            ));
        }
        let state = match outcome {
            Outcome::Succeeded => "succeeded",
            Outcome::Failed => "failed",
        };
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE client_actions SET state = ?3, finished_at = {NOW}, detail = ?4 \
             WHERE id = ?1 AND client_id = ?2 AND state = 'delivered' RETURNING {ACTION_COLUMNS}"
        )))
        .bind(action_id.to_string())
        .bind(client_id.to_string())
        .bind(state)
        .bind(detail)
        .fetch_optional(&self.pool)
        .await?;
        let Some(row) = row else {
            return match self.action(action_id).await? {
                Some(a) if a.client_id == client_id => Err(FleetError::ActionState(a.state)),
                _ => Err(FleetError::ActionNotFound),
            };
        };
        let action = action_from_row(&row)?;
        let _ = self
            .audit
            .audit(
                &format!("agent:{client_id}"),
                &format!("client.{}", action.kind.as_str()),
                &crate::storage::client_resource(client_id),
                if outcome == Outcome::Succeeded {
                    "succeeded"
                } else {
                    "failed"
                },
                &action.correlation_id,
                None,
                detail,
            )
            .await;
        self.events
            .publish("action", action.id, state, action.detail.clone());
        Ok(action)
    }

    /// Queues an action for an enrolled client, or sends `wake` at once.
    pub async fn request(
        &self,
        client_id: Uuid,
        kind: ActionKind,
        actor: &str,
        correlation_id: &str,
    ) -> Result<Action, FleetError> {
        let mac = self.enrolled(client_id).await?;
        if kind.needs_agent() {
            let has_agent: Option<String> =
                sqlx::query_scalar("SELECT client_id FROM agent_credentials WHERE client_id = ?1")
                    .bind(client_id.to_string())
                    .fetch_optional(&self.pool)
                    .await?;
            if has_agent.is_none() {
                return Err(FleetError::NoAgent);
            }
        } else if self.wake.is_none() {
            return Err(FleetError::WakeUnavailable);
        }
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "INSERT INTO client_actions (id, client_id, kind, requested_by, correlation_id, \
                                         expires_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, strftime('%Y-%m-%dT%H:%M:%fZ', 'now', ?6)) \
             RETURNING {ACTION_COLUMNS}"
        )))
        .bind(Uuid::new_v4().to_string())
        .bind(client_id.to_string())
        .bind(kind.as_str())
        .bind(actor)
        .bind(correlation_id)
        .bind(format!("+{} seconds", self.settings.action_ttl_seconds))
        .fetch_one(&self.pool)
        .await?;
        let mut action = action_from_row(&row)?;
        let resource = crate::storage::client_resource(client_id);
        let audit_action = format!("client.{}", kind.as_str());
        let _ = self
            .audit
            .audit(
                actor,
                &audit_action,
                &resource,
                "requested",
                correlation_id,
                None,
                None,
            )
            .await;
        self.events
            .publish("action", action.id, "queued", Some(kind.as_str().into()));

        if let (ActionKind::Wake, Some(wake)) = (kind, &self.wake) {
            let (state, detail) = match wake.send(mac) {
                Ok(()) => (
                    "succeeded",
                    "magic packet sent; whether the client woke is not observed".to_owned(),
                ),
                Err(err) => ("failed", format!("cannot send magic packet: {err}")),
            };
            let row = sqlx::query(sqlx::AssertSqlSafe(format!(
                "UPDATE client_actions SET state = ?2, delivered_at = {NOW}, finished_at = {NOW}, \
                   detail = ?3 WHERE id = ?1 RETURNING {ACTION_COLUMNS}"
            )))
            .bind(action.id.to_string())
            .bind(state)
            .bind(&detail)
            .fetch_one(&self.pool)
            .await?;
            action = action_from_row(&row)?;
            let _ = self
                .audit
                .audit(
                    actor,
                    &audit_action,
                    &resource,
                    state,
                    correlation_id,
                    None,
                    Some(&detail),
                )
                .await;
            self.events
                .publish("action", action.id, state, Some(detail));
        }
        Ok(action)
    }

    /// Cancels a queued action. One already delivered to an agent cannot be
    /// called back.
    pub async fn cancel(&self, action_id: Uuid, actor: &str) -> Result<Action, FleetError> {
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE client_actions SET state = 'cancelled', finished_at = {NOW}, \
               detail = 'cancelled by ' || ?2 \
             WHERE id = ?1 AND state = 'queued' RETURNING {ACTION_COLUMNS}"
        )))
        .bind(action_id.to_string())
        .bind(actor)
        .fetch_optional(&self.pool)
        .await?;
        match row {
            Some(row) => {
                let action = action_from_row(&row)?;
                self.events.publish("action", action.id, "cancelled", None);
                Ok(action)
            }
            None => match self.action(action_id).await? {
                Some(a) => Err(FleetError::ActionState(a.state)),
                None => Err(FleetError::ActionNotFound),
            },
        }
    }

    pub async fn action(&self, id: Uuid) -> Result<Option<Action>, StoreError> {
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT {ACTION_COLUMNS} FROM client_actions WHERE id = ?1"
        )))
        .bind(id.to_string())
        .fetch_optional(&self.pool)
        .await?;
        row.as_ref().map(action_from_row).transpose()
    }

    /// Newest first.
    pub async fn actions(&self, client_id: Uuid, limit: i64) -> Result<Vec<Action>, FleetError> {
        self.expire().await?;
        let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT {ACTION_COLUMNS} FROM client_actions WHERE client_id = ?1 \
             ORDER BY created_at DESC, id LIMIT ?2"
        )))
        .bind(client_id.to_string())
        .bind(limit)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.iter().map(action_from_row).collect::<Result<_, _>>()?)
    }

    /// Marks actions nobody collected in time as expired.
    pub async fn expire(&self) -> Result<usize, StoreError> {
        let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE client_actions SET state = 'expired', finished_at = {NOW}, \
               detail = coalesce(detail, 'no agent collected it before it expired') \
             WHERE state IN ('queued', 'delivered') AND expires_at <= {NOW} RETURNING id"
        )))
        .fetch_all(&self.pool)
        .await?;
        for row in &rows {
            if let Ok(id) = uuid_of(row, "id") {
                self.events.publish("action", id, "expired", None);
            }
        }
        Ok(rows.len())
    }

    /// Every client with its agent and observed runtime.
    pub async fn fleet(&self) -> Result<Vec<FleetEntry>, StoreError> {
        let rows = sqlx::query(
            "SELECT c.id, c.mac, c.state, a.issued_at, r.last_seen_at, r.peer, r.hostname, r.os, \
                    r.os_version, r.agent_version, r.uptime_seconds, r.system_disk, \
                    (julianday('now') - julianday(r.last_seen_at)) * 86400 < ?1 AS online \
             FROM clients c \
             LEFT JOIN agent_credentials a ON a.client_id = c.id \
             LEFT JOIN client_runtime r ON r.client_id = c.id \
             ORDER BY c.mac",
        )
        .bind(i64::from(self.settings.heartbeat_seconds) * 3)
        .fetch_all(&self.pool)
        .await?;
        rows.iter()
            .map(|row| {
                let mac: String = row.try_get("mac")?;
                let state: String = row.try_get("state")?;
                let last_seen: Option<String> = row.try_get("last_seen_at")?;
                let runtime = match last_seen {
                    None => None,
                    Some(last_seen_at) => Some(Runtime {
                        last_seen_at,
                        peer: row.try_get("peer")?,
                        hostname: row.try_get("hostname")?,
                        os: row.try_get("os")?,
                        os_version: row.try_get("os_version")?,
                        agent_version: row.try_get("agent_version")?,
                        uptime_seconds: row.try_get("uptime_seconds")?,
                        system_disk: row.try_get("system_disk")?,
                    }),
                };
                Ok(FleetEntry {
                    client_id: uuid_of(row, "id")?,
                    mac: mac
                        .parse()
                        .map_err(|_| StoreError::Corrupt(format!("invalid mac {mac:?}")))?,
                    enrolled: state == "enrolled",
                    agent_credential_issued_at: row.try_get("issued_at")?,
                    online: row.try_get::<Option<i64>, _>("online")? == Some(1),
                    runtime,
                })
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn magic_packet_layout() {
        let mac: MacAddress = "52:54:00:12:34:56".parse().unwrap();
        let p = magic_packet(mac);
        assert!(p[..6].iter().all(|b| *b == 0xff));
        for i in 0..16 {
            assert_eq!(
                &p[6 + i * 6..12 + i * 6],
                &[0x52, 0x54, 0x00, 0x12, 0x34, 0x56]
            );
        }
    }

    #[test]
    fn report_fields_are_bounded() {
        let mut r = Report {
            hostname: "pc-01".into(),
            os: "windows".into(),
            os_version: "10.0.26100".into(),
            agent_version: "0.1.0".into(),
            uptime_seconds: 5,
            system_disk: Some("iscsi".into()),
        };
        assert!(r.check().is_ok());
        r.hostname = "x".repeat(129);
        assert!(r.check().is_err());
        r.hostname = "a\nb".into();
        assert!(r.check().is_err());
    }
}
