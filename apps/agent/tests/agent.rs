//! The agent against the server's real agent listener on loopback.

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

use diskora_agent::{Agent, AgentConfig, Executor};
use diskora_server::agent_api::agent_router;
use diskora_server::events::EventBus;
use diskora_server::fleet::{ActionKind, FleetService, FleetSettings};

#[derive(Clone, Default)]
struct Recorder(Arc<Mutex<Vec<String>>>);

impl Executor for Recorder {
    fn start(&self, kind: &str) -> Result<String, String> {
        self.0.lock().unwrap().push(kind.to_owned());
        Ok(format!("{kind} recorded"))
    }
}

struct Lab {
    _dir: tempfile::TempDir,
    fleet: Arc<FleetService>,
    store: diskora_server::db::ClientStore,
    client: uuid::Uuid,
    config: AgentConfig,
}

async fn lab(execute: bool) -> Lab {
    let dir = tempfile::tempdir().unwrap();
    let store = diskora_server::db::ClientStore::open(&dir.path().join("catalog.db"))
        .await
        .unwrap();
    let client = store
        .discover("52:54:00:ab:cd:01".parse().unwrap())
        .await
        .unwrap();
    store.enroll(client.id).await.unwrap();
    let fleet = FleetService::new(
        store.clone(),
        Arc::new(EventBus::new()),
        FleetSettings::default(),
        None,
    );
    let token = fleet.issue_credential(client.id, "test").await.unwrap();
    let token_file = dir.path().join("agent.token");
    std::fs::write(&token_file, format!("{token}\n")).unwrap();

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let router = agent_router(fleet.clone());
    tokio::spawn(async move {
        axum::serve(
            listener,
            router.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .unwrap();
    });
    Lab {
        config: AgentConfig {
            server: format!("http://{addr}"),
            token_file,
            execute,
            ca_file: None,
        },
        _dir: dir,
        fleet,
        store,
        client: client.id,
    }
}

#[tokio::test]
async fn heartbeat_reports_and_runs_queued_actions() {
    let lab = lab(true).await;
    let recorder = Recorder::default();
    let agent = Agent::new(&lab.config, recorder.clone()).unwrap();

    // Nothing queued: a heartbeat records runtime only.
    agent.tick().await.unwrap();
    let fleet = lab.fleet.fleet().await.unwrap();
    assert!(fleet[0].online);
    assert_eq!(fleet[0].runtime.as_ref().unwrap().peer, "127.0.0.1");

    let action = lab
        .fleet
        .request(lab.client, ActionKind::Reboot, "otto", "corr-1")
        .await
        .unwrap();
    agent.tick().await.unwrap();
    assert_eq!(*recorder.0.lock().unwrap(), ["reboot"]);
    let done = lab.fleet.action(action.id).await.unwrap().unwrap();
    assert_eq!(done.state, "succeeded");
    assert_eq!(done.detail.as_deref(), Some("reboot recorded"));
    drop(lab.store);
}

#[tokio::test]
async fn disabled_execution_reports_failure_and_runs_nothing() {
    let lab = lab(false).await;
    let recorder = Recorder::default();
    let agent = Agent::new(&lab.config, recorder.clone()).unwrap();
    let action = lab
        .fleet
        .request(lab.client, ActionKind::Shutdown, "otto", "corr-2")
        .await
        .unwrap();
    agent.tick().await.unwrap();
    assert!(recorder.0.lock().unwrap().is_empty());
    let done = lab.fleet.action(action.id).await.unwrap().unwrap();
    assert_eq!(done.state, "failed");
    assert!(done.detail.unwrap().contains("execution disabled"));
}

#[tokio::test]
async fn revoked_credential_is_refused() {
    let lab = lab(true).await;
    let agent = Agent::new(&lab.config, Recorder::default()).unwrap();
    lab.fleet.revoke_credential(lab.client).await.unwrap();
    let err = agent.tick().await.unwrap_err();
    assert!(err.to_string().contains("401"), "{err}");
}

#[test]
fn malformed_tokens_are_refused_before_any_request() {
    let dir = tempfile::tempdir().unwrap();
    let token_file = dir.path().join("agent.token");
    std::fs::write(&token_file, "dsko_notanagenttoken").unwrap();
    let config = AgentConfig {
        server: "http://127.0.0.1:1".into(),
        token_file,
        execute: true,
        ca_file: None,
    };
    assert!(Agent::new(&config, Recorder::default()).is_err());
}
