//! v0.6.0 management: role enforcement, event-stream recovery, agents and
//! fleet actions, and Diskora Doctor. Storage uses the in-memory backend.

mod common;

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{Method, Request, StatusCode};
use axum::Router;
use diskora_server::agent_api::agent_router;
use diskora_server::api::{admin_router, AdminState, BootReadiness};
use diskora_server::auth::AdminToken;
use diskora_server::boot::{boot_router, BootService};
use diskora_server::config::StorageConfig;
use diskora_server::db::ClientStore;
use diskora_server::events::EventBus;
use diskora_server::fleet::{FleetService, FleetSettings, WakeSender};
use diskora_server::mac::MacAddress;
use diskora_server::storage::StorageService;
use diskora_storage::fake::FakeStorage;
use diskora_storage::IqnPrefix;
use http_body_util::BodyExt;
use serde_json::{json, Value};
use tokio::sync::watch;
use tower::ServiceExt;
use uuid::Uuid;

use common::{call, get, Lab, TOKEN};

const BASE: &str = "http://192.0.2.10:8080";
const MAC_A: &str = "52:54:00:aa:60:01";
const MAC_B: &str = "52:54:00:aa:60:02";

#[derive(Default)]
struct RecordingWake(Mutex<Vec<MacAddress>>);

struct Wake(Arc<RecordingWake>);

impl WakeSender for Wake {
    fn send(&self, mac: MacAddress) -> std::io::Result<()> {
        self.0 .0.lock().unwrap().push(mac);
        Ok(())
    }
}

struct Rig {
    lab: Lab,
    fake: Arc<FakeStorage>,
    store: ClientStore,
    admin: Router,
    boot: Router,
    agents: Router,
    wake: Arc<RecordingWake>,
    _shutdown: watch::Sender<bool>,
}

fn storage_config() -> StorageConfig {
    StorageConfig {
        helper_socket: "/run/diskora/helper.sock".into(),
        portal: "192.0.2.10:3260".parse().unwrap(),
        initiator_prefix: IqnPrefix::parse("iqn.2026-11.invalid.diskora").unwrap(),
        max_data_percent: 85.0,
        max_metadata_percent: 75.0,
        snapshot_retention: 7,
        job_workers: 2,
        bootstorm: Default::default(),
    }
}

impl Rig {
    async fn new() -> Self {
        Self::build(true).await
    }

    async fn build(with_wake: bool) -> Self {
        let lab = Lab::new();
        let fake = Arc::new(FakeStorage::new());
        let store = lab.store().await;
        let events = Arc::new(EventBus::new());
        let service = StorageService::with_events(
            store.clone(),
            fake.clone(),
            storage_config(),
            events.clone(),
        );
        service.recover_at_startup().await.unwrap();
        let (tx, rx) = watch::channel(false);
        service.spawn_workers(rx);
        let wake = Arc::new(RecordingWake::default());
        let fleet = FleetService::new(
            store.clone(),
            events.clone(),
            FleetSettings {
                heartbeat_seconds: 30,
                action_ttl_seconds: 600,
            },
            with_wake.then(|| Box::new(Wake(wake.clone())) as Box<dyn WakeSender>),
        );
        let mut state = AdminState::new(
            store.clone(),
            AdminToken::new(TOKEN).unwrap(),
            BootReadiness::Ready,
            Some(service.clone()),
        );
        state.fleet = fleet.clone();
        let admin = admin_router(state);
        let boot = boot_router(Arc::new(
            BootService::new(store.clone(), BASE, None).with_storage(service.clone()),
        ));
        Self {
            lab,
            fake,
            store,
            admin,
            boot,
            agents: agent_router(fleet),
            wake,
            _shutdown: tx,
        }
    }

    async fn as_(
        &self,
        token: &str,
        method: Method,
        uri: &str,
        body: Option<Value>,
    ) -> common::Reply {
        call(&self.admin, method, uri, Some(token), body).await
    }

    async fn operator(&self, name: &str, role: &str) -> String {
        let reply = self
            .as_(
                TOKEN,
                Method::POST,
                "/api/v1/operators",
                Some(json!({ "name": name, "role": role })),
            )
            .await;
        assert_eq!(reply.status, StatusCode::CREATED, "{}", reply.text());
        let token = reply.json()["token"].as_str().unwrap().to_owned();
        assert!(token.starts_with("dsko_"));
        token
    }

    /// Discovers `mac` through the boot listener and enrolls it.
    async fn enrolled(&self, mac: &str) -> Uuid {
        let reply = get(&self.boot, &format!("/boot/v1/clients/{mac}.ipxe"), None).await;
        assert_eq!(reply.status, StatusCode::OK);
        let clients = get(&self.admin, "/api/v1/clients", Some(TOKEN))
            .await
            .json();
        let id: Uuid = clients["clients"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["mac"] == mac)
            .unwrap()["id"]
            .as_str()
            .unwrap()
            .parse()
            .unwrap();
        let reply = self
            .as_(
                TOKEN,
                Method::POST,
                &format!("/api/v1/clients/{id}/enroll"),
                None,
            )
            .await;
        assert_eq!(reply.status, StatusCode::OK);
        id
    }

    async fn agent_token(&self, client: Uuid) -> String {
        let reply = self
            .as_(
                TOKEN,
                Method::POST,
                &format!("/api/v1/clients/{client}/agent-credential"),
                None,
            )
            .await;
        assert_eq!(reply.status, StatusCode::CREATED, "{}", reply.text());
        reply.json()["token"].as_str().unwrap().to_owned()
    }

    async fn agent(&self, token: &str, uri: &str, body: Value) -> common::Reply {
        let peer: SocketAddr = "192.0.2.50:50000".parse().unwrap();
        let request = Request::builder()
            .method(Method::POST)
            .uri(uri)
            .header("authorization", format!("Bearer {token}"))
            .header("content-type", "application/json")
            .extension(ConnectInfo(peer))
            .body(Body::from(body.to_string()))
            .unwrap();
        let response = self.agents.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let headers = response.headers().clone();
        let body = response
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec();
        common::Reply {
            status,
            headers,
            body,
        }
    }

    async fn heartbeat(&self, token: &str) -> common::Reply {
        self.agent(
            token,
            "/agent/v1/heartbeat",
            json!({
                "hostname": "pc-01", "os": "linux", "os_version": "6.8",
                "agent_version": "0.1.0", "uptime_seconds": 42, "system_disk": "iscsi"
            }),
        )
        .await
    }

    async fn audit(&self) -> Vec<Value> {
        get(&self.admin, "/api/v1/audit?limit=200", Some(TOKEN))
            .await
            .json()["entries"]
            .as_array()
            .unwrap()
            .clone()
    }
}

/// Every admin route, with a sample path. Used to prove each one has an
/// access policy.
const ROUTES: &[(&str, &str)] = &[
    ("GET", "/health"),
    ("GET", "/whoami"),
    ("GET", "/doctor"),
    ("GET", "/doctor/bundle"),
    ("GET", "/operators"),
    ("POST", "/operators"),
    ("POST", "/operators/00000000-0000-0000-0000-000000000000/revoke"),
    ("POST", "/operators/00000000-0000-0000-0000-000000000000/rotate"),
    ("GET", "/clients"),
    ("POST", "/clients/00000000-0000-0000-0000-000000000000/enroll"),
    ("PUT", "/clients/00000000-0000-0000-0000-000000000000/assignment"),
    ("POST", "/clients/00000000-0000-0000-0000-000000000000/agent-credential"),
    ("DELETE", "/clients/00000000-0000-0000-0000-000000000000/agent-credential"),
    ("GET", "/clients/00000000-0000-0000-0000-000000000000/actions"),
    ("POST", "/clients/00000000-0000-0000-0000-000000000000/actions"),
    ("POST", "/actions/00000000-0000-0000-0000-000000000000/cancel"),
    ("GET", "/fleet"),
    ("GET", "/alerts"),
    ("POST", "/alerts/00000000-0000-0000-0000-000000000000/ack"),
    ("GET", "/backups"),
    ("POST", "/backups"),
    ("GET", "/storage"),
    ("POST", "/storage/reconcile"),
    ("GET", "/storage/orphans"),
    ("GET", "/storage/metrics"),
    ("GET", "/storage/cache"),
    ("POST", "/storage/cache/attach"),
    ("POST", "/storage/cache/detach"),
    ("GET", "/images"),
    ("POST", "/images"),
    ("POST", "/images/import"),
    ("GET", "/images/x"),
    ("POST", "/images/x/publish"),
    ("POST", "/images/x/rollback"),
    ("POST", "/images/x/update"),
    ("POST", "/images/x/versions/1/retire"),
    ("POST", "/images/x/versions/1/export"),
    ("GET", "/sessions"),
    ("POST", "/sessions/00000000-0000-0000-0000-000000000000/recover"),
    ("GET", "/clients/00000000-0000-0000-0000-000000000000/session"),
    ("POST", "/clients/00000000-0000-0000-0000-000000000000/reset"),
    ("GET", "/clients/00000000-0000-0000-0000-000000000000/snapshots"),
    ("POST", "/clients/00000000-0000-0000-0000-000000000000/snapshots"),
    ("DELETE", "/clients/00000000-0000-0000-0000-000000000000/snapshots/00000000-0000-0000-0000-000000000000"),
    ("POST", "/clients/00000000-0000-0000-0000-000000000000/restore"),
    ("POST", "/clients/00000000-0000-0000-0000-000000000000/promote"),
    ("GET", "/clients/00000000-0000-0000-0000-000000000000/games"),
    ("PUT", "/clients/00000000-0000-0000-0000-000000000000/games/x"),
    ("DELETE", "/clients/00000000-0000-0000-0000-000000000000/games/x"),
    ("POST", "/clients/00000000-0000-0000-0000-000000000000/games/x/reset"),
    ("POST", "/clients/00000000-0000-0000-0000-000000000000/games/x/promote"),
    ("POST", "/game-disks/00000000-0000-0000-0000-000000000000/recover"),
    ("GET", "/jobs"),
    ("GET", "/jobs/00000000-0000-0000-0000-000000000000"),
    ("POST", "/jobs/00000000-0000-0000-0000-000000000000/cancel"),
    ("GET", "/audit"),
];

#[tokio::test]
async fn every_route_has_a_policy_and_roles_are_enforced() {
    let rig = Rig::new().await;
    let viewer = rig.operator("vera", "viewer").await;
    let operator = rig.operator("otto", "operator").await;
    let admin = rig.operator("ada", "admin").await;

    for (method, path) in ROUTES {
        let method: Method = method.parse().unwrap();
        let uri = format!("/api/v1{path}");
        for token in [&viewer, &operator, &admin] {
            let reply = rig.as_(token, method.clone(), &uri, Some(json!({}))).await;
            assert_ne!(reply.status, StatusCode::UNAUTHORIZED, "{method} {path}");
            if reply.status == StatusCode::FORBIDDEN {
                assert_eq!(
                    reply.json()["error"]["code"],
                    "forbidden",
                    "{method} {path} has no policy"
                );
            }
        }
        // An admin is never refused by policy.
        let reply = rig.as_(&admin, method.clone(), &uri, Some(json!({}))).await;
        assert_ne!(reply.status, StatusCode::FORBIDDEN, "{method} {path}");
        // Without a token, nothing but 401.
        let reply = call(&rig.admin, method.clone(), &uri, None, None).await;
        assert_eq!(reply.status, StatusCode::UNAUTHORIZED, "{method} {path}");
    }

    let client = rig.enrolled(MAC_A).await;
    // Viewer: reads, but cannot enroll, reset or manage operators.
    assert_eq!(
        rig.as_(&viewer, Method::GET, "/api/v1/clients", None)
            .await
            .status,
        StatusCode::OK
    );
    let refused = rig
        .as_(
            &viewer,
            Method::POST,
            &format!("/api/v1/clients/{client}/enroll"),
            None,
        )
        .await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN);
    assert_eq!(refused.json()["error"]["code"], "forbidden");
    assert_eq!(
        rig.as_(&viewer, Method::GET, "/api/v1/doctor/bundle", None)
            .await
            .status,
        StatusCode::FORBIDDEN
    );
    // Operator: fleet and storage work, but not accounts or recovery.
    assert_eq!(
        rig.as_(
            &operator,
            Method::POST,
            &format!("/api/v1/clients/{client}/enroll"),
            None
        )
        .await
        .status,
        StatusCode::OK
    );
    assert_eq!(
        rig.as_(&operator, Method::GET, "/api/v1/operators", None)
            .await
            .status,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        rig.as_(&operator, Method::POST, "/api/v1/storage/reconcile", None)
            .await
            .status,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        rig.as_(
            &operator,
            Method::POST,
            &format!("/api/v1/clients/{client}/agent-credential"),
            None
        )
        .await
        .status,
        StatusCode::FORBIDDEN
    );
    // Admin: accounts and recovery.
    assert_eq!(
        rig.as_(&admin, Method::GET, "/api/v1/operators", None)
            .await
            .status,
        StatusCode::OK
    );
    assert_eq!(
        rig.as_(&admin, Method::POST, "/api/v1/storage/reconcile", None)
            .await
            .status,
        StatusCode::OK
    );

    // whoami names the principal; the bootstrap token is an admin.
    let me = rig
        .as_(&operator, Method::GET, "/api/v1/whoami", None)
        .await
        .json();
    assert_eq!(me["name"], "otto");
    assert_eq!(me["role"], "operator");
    let me = rig
        .as_(TOKEN, Method::GET, "/api/v1/whoami", None)
        .await
        .json();
    assert_eq!(me["name"], "bootstrap");
    assert_eq!(me["role"], "admin");

    // Audit attributes actions to the operator and records refusals.
    let audit = rig.audit().await;
    assert!(audit.iter().any(|e| e["action"] == "client.enroll"
        && e["actor"] == "otto"
        && e["outcome"] == "succeeded"));
    assert!(audit
        .iter()
        .any(|e| e["actor"] == "vera" && e["outcome"] == "refused"));
    assert!(audit
        .iter()
        .any(|e| e["action"] == "client.discover" && e["actor"] == "boot-listener"));

    // Jobs record the operator as their actor.
    let reply = rig
        .as_(
            &operator,
            Method::POST,
            "/api/v1/images",
            Some(json!({ "name": "win11" })),
        )
        .await;
    assert_eq!(reply.status, StatusCode::CREATED, "{}", reply.text());
    let source = rig.lab.path("win11.raw");
    std::fs::write(&source, vec![7u8; 64 * 1024]).unwrap();
    let job = rig
        .as_(
            &operator,
            Method::POST,
            "/api/v1/images/import",
            Some(json!({ "image": "win11", "path": source, "format": "raw", "os_build": "26100" })),
        )
        .await;
    assert_eq!(job.status, StatusCode::ACCEPTED, "{}", job.text());
    assert_eq!(job.json()["actor"], "otto");
}

#[tokio::test]
async fn revoked_expired_and_rotated_tokens() {
    let rig = Rig::new().await;
    let token = rig.operator("rita", "operator").await;
    let list = rig
        .as_(TOKEN, Method::GET, "/api/v1/operators", None)
        .await
        .json();
    let id = list["operators"][0]["id"].as_str().unwrap().to_owned();
    // The listing never carries a token or its digest.
    assert!(!list.to_string().contains(&token));
    assert!(!list.to_string().contains("token_hash"));

    // Duplicate and reserved names.
    let dup = rig
        .as_(
            TOKEN,
            Method::POST,
            "/api/v1/operators",
            Some(json!({ "name": "rita", "role": "viewer" })),
        )
        .await;
    assert_eq!(dup.status, StatusCode::CONFLICT);
    let reserved = rig
        .as_(
            TOKEN,
            Method::POST,
            "/api/v1/operators",
            Some(json!({ "name": "bootstrap", "role": "viewer" })),
        )
        .await;
    assert_eq!(reserved.status, StatusCode::BAD_REQUEST);
    let past = rig
        .as_(
            TOKEN,
            Method::POST,
            "/api/v1/operators",
            Some(json!({ "name": "old", "role": "viewer", "expires_at": "2001-01-01T00:00:00Z" })),
        )
        .await;
    assert_eq!(past.status, StatusCode::BAD_REQUEST);

    // Rotation: the old token stops working at once.
    let rotated = rig
        .as_(
            TOKEN,
            Method::POST,
            &format!("/api/v1/operators/{id}/rotate"),
            None,
        )
        .await;
    assert_eq!(rotated.status, StatusCode::OK, "{}", rotated.text());
    let new_token = rotated.json()["token"].as_str().unwrap().to_owned();
    assert_ne!(new_token, token);
    assert_eq!(
        rig.as_(&token, Method::GET, "/api/v1/whoami", None)
            .await
            .status,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        rig.as_(&new_token, Method::GET, "/api/v1/whoami", None)
            .await
            .status,
        StatusCode::OK
    );

    // Expiry is enforced.
    sqlx::query("UPDATE operators SET expires_at = '2001-01-01T00:00:00.000Z' WHERE id = ?1")
        .bind(&id)
        .execute(rig.store.pool())
        .await
        .unwrap();
    assert_eq!(
        rig.as_(&new_token, Method::GET, "/api/v1/whoami", None)
            .await
            .status,
        StatusCode::UNAUTHORIZED
    );
    sqlx::query("UPDATE operators SET expires_at = NULL WHERE id = ?1")
        .bind(&id)
        .execute(rig.store.pool())
        .await
        .unwrap();

    // Revocation is final.
    let revoked = rig
        .as_(
            TOKEN,
            Method::POST,
            &format!("/api/v1/operators/{id}/revoke"),
            None,
        )
        .await;
    assert_eq!(revoked.status, StatusCode::OK);
    assert_eq!(
        rig.as_(&new_token, Method::GET, "/api/v1/whoami", None)
            .await
            .status,
        StatusCode::UNAUTHORIZED
    );
    let again = rig
        .as_(
            TOKEN,
            Method::POST,
            &format!("/api/v1/operators/{id}/rotate"),
            None,
        )
        .await;
    assert_eq!(again.status, StatusCode::CONFLICT);

    let audit = rig.audit().await;
    for action in ["operator.create", "operator.rotate", "operator.revoke"] {
        assert!(
            audit
                .iter()
                .any(|e| e["action"] == action && e["actor"] == "bootstrap"),
            "{action}"
        );
    }
}

/// Reads SSE frames from `/api/v1/events` until `want` events (other than
/// `hello`) have arrived or a second passes.
async fn read_events(
    admin: &Router,
    last_event_id: Option<&str>,
    want: usize,
) -> Vec<(String, Option<String>, String)> {
    let mut builder = Request::builder()
        .uri("/api/v1/events")
        .header("authorization", format!("Bearer {TOKEN}"));
    if let Some(id) = last_event_id {
        builder = builder.header("last-event-id", id);
    }
    let response = admin
        .clone()
        .oneshot(builder.body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let mut body = response.into_body();
    let mut text = String::new();
    let mut events = Vec::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
    while events.len() < want {
        let frame = match tokio::time::timeout_at(deadline, body.frame()).await {
            Ok(Some(Ok(frame))) => frame,
            _ => break,
        };
        if let Some(data) = frame.data_ref() {
            text.push_str(&String::from_utf8_lossy(data));
        }
        while let Some(end) = text.find("\n\n") {
            let block: String = text.drain(..end + 2).collect();
            let mut kind = String::from("message");
            let mut id = None;
            let mut data = String::new();
            for line in block.lines() {
                if let Some(v) = line.strip_prefix("event: ") {
                    kind = v.to_owned();
                } else if let Some(v) = line.strip_prefix("id: ") {
                    id = Some(v.to_owned());
                } else if let Some(v) = line.strip_prefix("data: ") {
                    data.push_str(v);
                }
            }
            if kind != "hello" && !block.trim().is_empty() && !block.starts_with(':') {
                events.push((kind, id, data));
            }
        }
    }
    events
}

#[tokio::test]
async fn event_stream_replays_after_a_disconnect_or_asks_for_a_resync() {
    let rig = Rig::new().await;
    let client = rig.enrolled(MAC_A).await;
    let _agent = rig.agent_token(client).await;

    // First action; remember its event ID, then "disconnect".
    let first = rig
        .as_(
            TOKEN,
            Method::POST,
            &format!("/api/v1/clients/{client}/actions"),
            Some(json!({ "kind": "reboot" })),
        )
        .await;
    assert_eq!(first.status, StatusCode::ACCEPTED, "{}", first.text());
    let replay = read_events(&rig.admin, Some("00000000-0"), 1).await;
    assert_eq!(replay[0].0, "resync", "a foreign epoch must resync");

    // Catch the current position by replaying from a known event.
    let all = rig
        .as_(
            TOKEN,
            Method::GET,
            &format!("/api/v1/clients/{client}/actions"),
            None,
        )
        .await
        .json();
    let first_id = all["actions"][0]["id"].as_str().unwrap().to_owned();
    // Cancel it and queue another while nobody is listening.
    rig.as_(
        TOKEN,
        Method::POST,
        &format!("/api/v1/actions/{first_id}/cancel"),
        None,
    )
    .await;
    rig.as_(
        TOKEN,
        Method::POST,
        &format!("/api/v1/clients/{client}/actions"),
        Some(json!({ "kind": "shutdown" })),
    )
    .await;

    // Find the event ID of the first "queued" event by replaying from the
    // start of this epoch.
    let hello = {
        let response = rig
            .admin
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/events")
                    .header("authorization", format!("Bearer {TOKEN}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let mut body = response.into_body();
        let frame = body.frame().await.unwrap().unwrap();
        String::from_utf8_lossy(frame.data_ref().unwrap()).to_string()
    };
    let epoch = hello
        .split("\"epoch\":\"")
        .nth(1)
        .unwrap()
        .split('"')
        .next()
        .unwrap()
        .to_owned();
    let replayed = read_events(&rig.admin, Some(&format!("{epoch}-0")), 50).await;
    let kinds: Vec<_> = replayed
        .iter()
        .filter(|(k, _, _)| k == "action")
        .map(|(_, _, d)| {
            serde_json::from_str::<Value>(d).unwrap()["state"]
                .as_str()
                .unwrap()
                .to_owned()
        })
        .collect();
    assert_eq!(kinds, ["queued", "cancelled", "queued"], "{replayed:?}");

    // Reconnecting from the second-to-last event replays only the last.
    let (_, Some(cancel_id), _) = replayed
        .iter()
        .find(|(k, _, d)| k == "action" && d.contains("cancelled"))
        .unwrap()
    else {
        panic!("event without id");
    };
    let tail = read_events(&rig.admin, Some(cancel_id), 1).await;
    assert_eq!(tail.len(), 1);
    assert!(tail[0].2.contains("\"queued\""));
    assert!(tail[0].2.contains("shutdown"));
}

#[tokio::test]
async fn agents_carry_out_authorized_actions_for_their_own_client_only() {
    let rig = Rig::new().await;
    // Credentials need an enrolled client.
    get(&rig.boot, &format!("/boot/v1/clients/{MAC_B}.ipxe"), None).await;
    let unenrolled = rig.store.list().await.unwrap()[0].id;
    let reply = rig
        .as_(
            TOKEN,
            Method::POST,
            &format!("/api/v1/clients/{unenrolled}/agent-credential"),
            None,
        )
        .await;
    assert_eq!(reply.status, StatusCode::CONFLICT);

    let a = rig.enrolled(MAC_A).await;
    let b = rig.enrolled(MAC_B).await;
    // Without an agent there is nobody to reboot the client.
    let reply = rig
        .as_(
            TOKEN,
            Method::POST,
            &format!("/api/v1/clients/{a}/actions"),
            Some(json!({ "kind": "reboot" })),
        )
        .await;
    assert_eq!(reply.status, StatusCode::CONFLICT);
    assert_eq!(reply.json()["error"]["code"], "no_agent");

    let token_a = rig.agent_token(a).await;
    let token_b = rig.agent_token(b).await;
    assert!(token_a.starts_with("dska_"));
    // An agent token is not an operator token.
    assert_eq!(
        rig.as_(&token_a, Method::GET, "/api/v1/clients", None)
            .await
            .status,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        rig.heartbeat("dska_nope").await.status,
        StatusCode::UNAUTHORIZED
    );

    let operator = rig.operator("otto", "operator").await;
    let action = rig
        .as_(
            &operator,
            Method::POST,
            &format!("/api/v1/clients/{a}/actions"),
            Some(json!({ "kind": "reboot" })),
        )
        .await;
    assert_eq!(action.status, StatusCode::ACCEPTED);
    let action = action.json();
    assert_eq!(action["state"], "queued");
    assert_eq!(action["requested_by"], "otto");
    let action_id = action["id"].as_str().unwrap().to_owned();

    // B's agent does not see A's action.
    let beat_b = rig.heartbeat(&token_b).await.json();
    assert!(beat_b["actions"].as_array().unwrap().is_empty());
    // A's agent collects it.
    let beat_a = rig.heartbeat(&token_a).await;
    assert_eq!(beat_a.status, StatusCode::OK, "{}", beat_a.text());
    let beat_a = beat_a.json();
    assert_eq!(beat_a["client_id"], a.to_string());
    assert_eq!(beat_a["actions"][0]["id"], action_id.as_str());
    assert_eq!(beat_a["actions"][0]["state"], "delivered");
    // Delivered once only.
    assert!(rig.heartbeat(&token_a).await.json()["actions"]
        .as_array()
        .unwrap()
        .is_empty());
    // A delivered action cannot be cancelled.
    let cancel = rig
        .as_(
            &operator,
            Method::POST,
            &format!("/api/v1/actions/{action_id}/cancel"),
            None,
        )
        .await;
    assert_eq!(cancel.status, StatusCode::CONFLICT);

    // B cannot complete A's action.
    let uri = format!("/agent/v1/actions/{action_id}/result");
    let wrong = rig
        .agent(&token_b, &uri, json!({ "outcome": "succeeded" }))
        .await;
    assert_eq!(wrong.status, StatusCode::NOT_FOUND);
    let done = rig
        .agent(
            &token_a,
            &uri,
            json!({ "outcome": "succeeded", "detail": "reboot started" }),
        )
        .await;
    assert_eq!(done.status, StatusCode::OK, "{}", done.text());
    assert_eq!(done.json()["state"], "succeeded");
    let twice = rig
        .agent(&token_a, &uri, json!({ "outcome": "failed" }))
        .await;
    assert_eq!(twice.status, StatusCode::CONFLICT);

    // Fleet view: A online with its report.
    let fleet = rig
        .as_(TOKEN, Method::GET, "/api/v1/fleet", None)
        .await
        .json();
    let entry = fleet["clients"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["client_id"] == a.to_string())
        .unwrap()
        .clone();
    assert_eq!(entry["online"], true);
    assert_eq!(entry["runtime"]["hostname"], "pc-01");
    assert_eq!(entry["runtime"]["peer"], "192.0.2.50");
    assert_eq!(entry["runtime"]["system_disk"], "iscsi");

    // Queued actions that nobody collects expire.
    let stale = rig
        .as_(
            &operator,
            Method::POST,
            &format!("/api/v1/clients/{b}/actions"),
            Some(json!({ "kind": "shutdown" })),
        )
        .await
        .json();
    sqlx::query("UPDATE client_actions SET expires_at = '2001-01-01T00:00:00.000Z' WHERE id = ?1")
        .bind(stale["id"].as_str().unwrap())
        .execute(rig.store.pool())
        .await
        .unwrap();
    assert!(rig.heartbeat(&token_b).await.json()["actions"]
        .as_array()
        .unwrap()
        .is_empty());
    let listed = rig
        .as_(
            TOKEN,
            Method::GET,
            &format!("/api/v1/clients/{b}/actions"),
            None,
        )
        .await
        .json();
    assert_eq!(listed["actions"][0]["state"], "expired");

    // Wake-on-LAN goes out from the server with the client's MAC.
    let wake = rig
        .as_(
            &operator,
            Method::POST,
            &format!("/api/v1/clients/{b}/actions"),
            Some(json!({ "kind": "wake" })),
        )
        .await;
    assert_eq!(wake.status, StatusCode::ACCEPTED);
    assert_eq!(wake.json()["state"], "succeeded");
    assert_eq!(
        *rig.wake.0.lock().unwrap(),
        vec![MAC_B.parse::<MacAddress>().unwrap()]
    );

    // Revoking the credential locks the agent out.
    let revoke = rig
        .as_(
            TOKEN,
            Method::DELETE,
            &format!("/api/v1/clients/{a}/agent-credential"),
            None,
        )
        .await;
    assert_eq!(revoke.status, StatusCode::NO_CONTENT);
    assert_eq!(
        rig.heartbeat(&token_a).await.status,
        StatusCode::UNAUTHORIZED
    );

    // The trail: who asked, and what the agent reported.
    let audit = rig.audit().await;
    assert!(audit.iter().any(|e| e["action"] == "client.reboot"
        && e["actor"] == "otto"
        && e["outcome"] == "requested"));
    assert!(audit.iter().any(|e| e["action"] == "client.reboot"
        && e["actor"] == format!("agent:{a}")
        && e["outcome"] == "succeeded"));
    assert!(audit
        .iter()
        .any(|e| e["action"] == "agent.credential.issue"));
    assert!(audit
        .iter()
        .any(|e| e["action"] == "agent.credential.revoke"));
}

#[tokio::test]
async fn wake_needs_a_boot_segment() {
    let rig = Rig::build(false).await;
    let a = rig.enrolled(MAC_A).await;
    let reply = rig
        .as_(
            TOKEN,
            Method::POST,
            &format!("/api/v1/clients/{a}/actions"),
            Some(json!({ "kind": "wake" })),
        )
        .await;
    assert_eq!(reply.status, StatusCode::CONFLICT);
    assert_eq!(reply.json()["error"]["code"], "wake_unavailable");
    let bad = rig
        .as_(
            TOKEN,
            Method::POST,
            &format!("/api/v1/clients/{a}/actions"),
            Some(json!({ "kind": "format-c" })),
        )
        .await;
    assert_eq!(bad.status, StatusCode::BAD_REQUEST);
}

fn check<'a>(report: &'a Value, id: &str) -> &'a Value {
    report["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["id"] == id)
        .unwrap_or_else(|| panic!("no check {id}: {report}"))
}

#[tokio::test]
async fn doctor_reports_problems_with_remedies_and_bundles_without_secrets() {
    let rig = Rig::new().await;
    let report = rig
        .as_(TOKEN, Method::GET, "/api/v1/doctor", None)
        .await
        .json();
    assert_eq!(report["status"], "ok", "{report}");
    assert_eq!(check(&report, "catalog.integrity")["status"], "ok");
    assert_eq!(check(&report, "storage.helper")["status"], "ok");

    // Near the data threshold: warn. At the metadata threshold: fail.
    rig.fake.set_usage(80.0, 75.0);
    let report = rig
        .as_(TOKEN, Method::GET, "/api/v1/doctor", None)
        .await
        .json();
    assert_eq!(report["status"], "fail");
    assert_eq!(check(&report, "storage.pool.data")["status"], "warn");
    assert_eq!(check(&report, "storage.pool.metadata")["status"], "fail");
    assert!(check(&report, "storage.pool.metadata")["remedy"].is_string());

    // The helper is down: say so, with what to check.
    rig.fake.set_available(false);
    let report = rig
        .as_(TOKEN, Method::GET, "/api/v1/doctor", None)
        .await
        .json();
    let helper = check(&report, "storage.helper");
    assert_eq!(helper["status"], "fail");
    assert!(helper["remedy"]
        .as_str()
        .unwrap()
        .contains("diskora-helper"));
    rig.fake.set_available(true);
    rig.fake.set_usage(10.0, 10.0);

    // A silent agent is a warning.
    let a = rig.enrolled(MAC_A).await;
    let agent = rig.agent_token(a).await;
    let report = rig
        .as_(TOKEN, Method::GET, "/api/v1/doctor", None)
        .await
        .json();
    assert_eq!(check(&report, "fleet.agents")["status"], "warn");
    rig.heartbeat(&agent).await;
    let report = rig
        .as_(TOKEN, Method::GET, "/api/v1/doctor", None)
        .await
        .json();
    assert_eq!(check(&report, "fleet.agents")["status"], "ok");

    // The bundle holds the report and recent state, and no secret.
    let operator = rig.operator("otto", "operator").await;
    let bundle = rig
        .as_(&operator, Method::GET, "/api/v1/doctor/bundle", None)
        .await;
    assert_eq!(bundle.status, StatusCode::OK);
    assert!(bundle.headers["content-disposition"]
        .to_str()
        .unwrap()
        .contains("attachment"));
    let text = bundle.text();
    let json: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(json["bundle_format"], 1);
    assert!(json["doctor"]["checks"].is_array());
    for secret in [TOKEN, operator.as_str(), agent.as_str()] {
        assert!(!text.contains(secret), "bundle leaks a token");
    }
    assert!(!text.contains("token_hash"));
    assert!(!text.contains("chap"));
    assert!(rig
        .audit()
        .await
        .iter()
        .any(|e| e["action"] == "doctor.bundle" && e["actor"] == "otto"));
}
