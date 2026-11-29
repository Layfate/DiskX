//! v0.8.0 operations: health alerts (with webhook delivery) and backup
//! sets with offline restore onto an empty server, on the in-memory
//! storage backend.

mod common;

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use axum::http::{Method, StatusCode};
use axum::Router;
use diskora_server::alerts::{AlertService, Webhook};
use diskora_server::api::{admin_router, AdminState, BootReadiness};
use diskora_server::auth::AdminToken;
use diskora_server::boot::{boot_router, BootService};
use diskora_server::config::{BackupConfig, StorageConfig};
use diskora_server::db::ClientStore;
use diskora_server::doctor::{Check, Report, Status};
use diskora_server::events::EventBus;
use diskora_server::storage::backup::{restore_offline, Manifest, RestoreError};
use diskora_server::storage::StorageService;
use diskora_storage::fake::FakeStorage;
use diskora_storage::IqnPrefix;
use serde_json::{json, Value};
use tokio::sync::watch;
use uuid::Uuid;

use common::{call, get, Lab, TOKEN};

const BASE: &str = "http://192.0.2.10:8080";
const MAC: &str = "52:54:00:aa:80:01";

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

struct Rig {
    fake: Arc<FakeStorage>,
    store: ClientStore,
    service: Arc<StorageService>,
    admin: Router,
    boot: Router,
    _shutdown: watch::Sender<bool>,
}

impl Rig {
    async fn on(catalog: &Path, fake: Arc<FakeStorage>, backup_dir: Option<PathBuf>) -> Self {
        let store = ClientStore::open(catalog).await.unwrap();
        let events = Arc::new(EventBus::new());
        let service =
            StorageService::with_events(store.clone(), fake.clone(), storage_config(), events);
        service.recover_at_startup().await.unwrap();
        let (tx, rx) = watch::channel(false);
        service.spawn_workers(rx);
        let mut state = AdminState::new(
            store.clone(),
            AdminToken::new(TOKEN).unwrap(),
            BootReadiness::Ready,
            Some(service.clone()),
        );
        state.backup = backup_dir.map(|dir| {
            Arc::new(BackupConfig {
                dir,
                max_age_hours: 26,
            })
        });
        Self {
            admin: admin_router(state),
            boot: boot_router(Arc::new(
                BootService::new(store.clone(), BASE, None).with_storage(service.clone()),
            )),
            fake,
            store,
            service,
            _shutdown: tx,
        }
    }

    async fn api(&self, method: Method, uri: &str, body: Option<Value>) -> common::Reply {
        call(&self.admin, method, uri, Some(TOKEN), body).await
    }

    async fn job(&self, method: Method, uri: &str, body: Option<Value>) -> Value {
        let reply = self.api(method, uri, body).await;
        assert_eq!(
            reply.status,
            StatusCode::ACCEPTED,
            "{uri}: {}",
            reply.text()
        );
        let id = reply.json()["id"].as_str().unwrap().to_owned();
        self.wait(&id).await
    }

    async fn wait(&self, id: &str) -> Value {
        for _ in 0..40 {
            let job = get(
                &self.admin,
                &format!("/api/v1/jobs/{id}?wait=5"),
                Some(TOKEN),
            )
            .await
            .json();
            if ["succeeded", "failed", "cancelled"].contains(&job["state"].as_str().unwrap()) {
                return job;
            }
        }
        panic!("job {id} did not finish");
    }

    async fn doctor_check(&self, id: &str) -> Value {
        let report = self.api(Method::GET, "/api/v1/doctor", None).await.json();
        report["checks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["id"] == id)
            .unwrap()
            .clone()
    }
}

fn check(id: &str, status: Status, summary: &str) -> Check {
    serde_json::from_value(
        json!({ "id": id, "status": status, "summary": summary, "remedy": "fix it" }),
    )
    .unwrap()
}

fn report(checks: Vec<Check>) -> Report {
    Report {
        status: Status::Ok,
        version: "test".into(),
        checks,
    }
}

#[tokio::test]
async fn alerts_open_update_resolve_and_notify() {
    // A webhook receiver on loopback.
    let received: Arc<Mutex<Vec<Value>>> = Arc::default();
    let sink = received.clone();
    let app = Router::new().route(
        "/hook",
        axum::routing::post(move |axum::Json(body): axum::Json<Value>| {
            let sink = sink.clone();
            async move {
                sink.lock().unwrap().push(body);
                StatusCode::NO_CONTENT
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await });

    let lab = Lab::new();
    let store = lab.store().await;
    let events = Arc::new(EventBus::new());
    let mut live = events.subscribe(None).live;
    let alerts = AlertService::new(
        store.pool().clone(),
        events,
        Some(Webhook::new(&format!("http://{addr}/hook"), None).unwrap()),
    );

    let r = alerts
        .evaluate(&report(vec![
            check("storage.pool.data", Status::Warn, "80% used"),
            check("catalog.integrity", Status::Ok, "fine"),
        ]))
        .await
        .unwrap();
    assert_eq!((r.opened, r.updated, r.resolved), (1, 0, 0));
    // The same problem again: still one open alert, nothing new.
    let r = alerts
        .evaluate(&report(vec![check(
            "storage.pool.data",
            Status::Warn,
            "80% used",
        )]))
        .await
        .unwrap();
    assert_eq!((r.opened, r.updated, r.resolved), (0, 0, 0));
    // Worse: updated in place.
    let r = alerts
        .evaluate(&report(vec![check(
            "storage.pool.data",
            Status::Fail,
            "86% used",
        )]))
        .await
        .unwrap();
    assert_eq!((r.opened, r.updated), (0, 1));
    let open = alerts.list(true).await.unwrap();
    assert_eq!(open.len(), 1);
    assert_eq!(open[0].severity, "fail");
    assert_eq!(open[0].remedy.as_deref(), Some("fix it"));

    let acked = alerts.acknowledge(open[0].id, "otto").await.unwrap();
    assert_eq!(acked.acknowledged_by.as_deref(), Some("otto"));
    let again = alerts.acknowledge(open[0].id, "vera").await.unwrap();
    assert_eq!(
        again.acknowledged_by.as_deref(),
        Some("otto"),
        "first ack is kept"
    );

    // Fixed: resolved; a later recurrence is a new alert.
    let r = alerts
        .evaluate(&report(vec![check(
            "storage.pool.data",
            Status::Ok,
            "40% used",
        )]))
        .await
        .unwrap();
    assert_eq!(r.resolved, 1);
    assert!(alerts.list(true).await.unwrap().is_empty());
    alerts
        .evaluate(&report(vec![check(
            "storage.pool.data",
            Status::Warn,
            "81% used",
        )]))
        .await
        .unwrap();
    assert_eq!(alerts.list(false).await.unwrap().len(), 2);

    // Events and webhook deliveries.
    let mut states = Vec::new();
    while let Ok(ev) = live.try_recv() {
        states.push(ev.state);
    }
    assert_eq!(
        states,
        [
            "opened",
            "acknowledged",
            "acknowledged",
            "resolved",
            "opened"
        ]
    );
    for _ in 0..50 {
        if received.lock().unwrap().len() >= 3 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    let got = received.lock().unwrap().clone();
    let events: Vec<_> = got
        .iter()
        .map(|b| b["event"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(events, ["opened", "resolved", "opened"]);
    assert_eq!(got[0]["alert"]["key"], "storage.pool.data");
    assert_eq!(got[0]["source"], "diskora");
}

#[tokio::test]
async fn alerts_api_and_roles() {
    let lab = Lab::new();
    let rig = Rig::on(&lab.catalog(), Arc::new(FakeStorage::new()), None).await;
    rig.fake.set_usage(90.0, 10.0);
    let state_report = rig.api(Method::GET, "/api/v1/doctor", None).await.json();
    let report: Report = serde_json::from_value(state_report).unwrap();
    let alerts = AlertService::new(rig.store.pool().clone(), Arc::new(EventBus::new()), None);
    alerts.evaluate(&report).await.unwrap();

    let list = rig.api(Method::GET, "/api/v1/alerts", None).await.json();
    let alert = list["alerts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["key"] == "storage.pool.data")
        .unwrap()
        .clone();
    assert_eq!(alert["severity"], "fail");
    let viewer = rig
        .api(
            Method::POST,
            "/api/v1/operators",
            Some(json!({ "name": "vera", "role": "viewer" })),
        )
        .await
        .json()["token"]
        .as_str()
        .unwrap()
        .to_owned();
    let uri = format!("/api/v1/alerts/{}/ack", alert["id"].as_str().unwrap());
    assert_eq!(
        call(&rig.admin, Method::POST, &uri, Some(&viewer), None)
            .await
            .status,
        StatusCode::FORBIDDEN
    );
    let acked = rig.api(Method::POST, &uri, None).await;
    assert_eq!(acked.status, StatusCode::OK);
    assert_eq!(acked.json()["acknowledged_by"], "bootstrap");
}

#[tokio::test]
async fn backup_then_restore_onto_an_empty_server_boots_the_client_again() {
    let lab = Lab::new();
    let backups = lab.path("backups");
    std::fs::create_dir_all(&backups).unwrap();
    let rig = Rig::on(
        &lab.catalog(),
        Arc::new(FakeStorage::new()),
        Some(backups.clone()),
    )
    .await;

    // Without a backup, Doctor says so.
    assert_eq!(rig.doctor_check("backup.age").await["status"], "warn");

    // An image with two versions, one published, and a persistent client.
    let reply = rig
        .api(
            Method::POST,
            "/api/v1/images",
            Some(json!({ "name": "win11" })),
        )
        .await;
    assert_eq!(reply.status, StatusCode::CREATED);
    for (n, fill) in [(1u8, 0x11u8), (2, 0x22)] {
        let src = lab.path(&format!("v{n}.raw"));
        std::fs::write(&src, vec![fill; 64 * 1024]).unwrap();
        let job = rig
            .job(
                Method::POST,
                "/api/v1/images/import",
                Some(json!({ "image": "win11", "path": src, "format": "raw" })),
            )
            .await;
        assert_eq!(job["state"], "succeeded", "{job}");
    }
    let job = rig
        .job(
            Method::POST,
            "/api/v1/images/win11/publish",
            Some(json!({ "version": 1 })),
        )
        .await;
    assert_eq!(job["state"], "succeeded");
    let client = rig.store.discover(MAC.parse().unwrap()).await.unwrap();
    rig.store.enroll(client.id).await.unwrap();
    let reply = rig
        .api(
            Method::PUT,
            &format!("/api/v1/clients/{}/assignment", client.id),
            Some(json!({ "profile": "system-disk", "image": "win11", "writeback": "persistent" })),
        )
        .await;
    assert_eq!(reply.status, StatusCode::OK);
    let script = get(&rig.boot, &format!("/boot/v1/clients/{MAC}.ipxe"), None)
        .await
        .text();
    assert!(script.contains("sanboot"), "{script}");

    // Backups are admin-only.
    let operator = rig
        .api(
            Method::POST,
            "/api/v1/operators",
            Some(json!({ "name": "otto", "role": "operator" })),
        )
        .await
        .json()["token"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(
        call(
            &rig.admin,
            Method::POST,
            "/api/v1/backups",
            Some(&operator),
            None
        )
        .await
        .status,
        StatusCode::FORBIDDEN
    );
    let job = rig.job(Method::POST, "/api/v1/backups", None).await;
    assert_eq!(job["state"], "succeeded", "{job}");
    let manifest_path = PathBuf::from(job["result"]["manifest"].as_str().unwrap());
    let manifest = Manifest::load(&manifest_path).unwrap();
    assert_eq!(manifest.versions.len(), 2);
    let images = rig
        .api(Method::GET, "/api/v1/images/win11", None)
        .await
        .json();
    for v in &manifest.versions {
        let recorded = images["versions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|x| x["id"] == v.id.to_string())
            .unwrap()["blake3"]
            .clone();
        assert_eq!(recorded, v.blake3);
        let bytes = std::fs::read(backups.join(&v.file)).unwrap();
        assert_eq!(blake3::hash(&bytes).to_hex().to_string(), v.blake3);
    }
    let list = rig.api(Method::GET, "/api/v1/backups", None).await.json();
    assert_eq!(list["backups"].as_array().unwrap().len(), 1);
    assert_eq!(rig.doctor_check("backup.age").await["status"], "ok");
    let version1 = images["versions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|x| x["number"] == 1)
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();

    // A replacement server: no catalog, an empty pool.
    let new = Lab::new();
    // Refused onto a server that already has a catalog.
    let err = restore_offline(&manifest_path, &lab.catalog())
        .await
        .unwrap_err();
    assert!(matches!(err, RestoreError::CatalogExists(_)), "{err}");
    // Refused when a file was tampered with; nothing is written.
    let v = &manifest.versions[0];
    let tampered = new.path("tampered");
    std::fs::create_dir_all(&tampered).unwrap();
    for entry in std::fs::read_dir(&backups).unwrap() {
        let e = entry.unwrap();
        std::fs::copy(e.path(), tampered.join(e.file_name())).unwrap();
    }
    let mut bytes = std::fs::read(tampered.join(&v.file)).unwrap();
    bytes[100] ^= 0xff;
    std::fs::write(tampered.join(&v.file), bytes).unwrap();
    let err = restore_offline(
        &tampered.join(manifest_path.file_name().unwrap()),
        &new.catalog(),
    )
    .await
    .unwrap_err();
    assert!(
        matches!(err, RestoreError::Mismatch { what: "BLAKE3", .. }),
        "{err}"
    );
    assert!(!new.catalog().exists());

    let report = restore_offline(&manifest_path, &new.catalog())
        .await
        .unwrap();
    assert_eq!(report.versions_verified, 2);
    assert_eq!(report.sessions_settled, 1);

    let fresh = Arc::new(FakeStorage::new());
    let restored = Rig::on(&new.catalog(), fresh.clone(), Some(backups.clone())).await;
    let job = restored.wait(&report.restore_job.to_string()).await;
    assert_eq!(job["state"], "succeeded", "{job}");
    assert_eq!(job["result"]["restored"], 2);

    // The restored bases hold the same bytes, and the client boots again,
    // still enrolled and assigned, onto the published version.
    let view = restored
        .api(Method::GET, "/api/v1/images/win11", None)
        .await
        .json();
    assert_eq!(view["published_version"], 1);
    let script = get(
        &restored.boot,
        &format!("/boot/v1/clients/{MAC}.ipxe"),
        None,
    )
    .await
    .text();
    assert!(script.contains("sanboot"), "{script}");
    let session = restored
        .service
        .catalog
        .live_session(client.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(session.version_id.to_string(), version1);
    assert!(fresh
        .volume_names()
        .iter()
        .any(|n| n.as_str().starts_with("dsk-v-")));

    // Running the restore job again changes nothing.
    let rerun = restored
        .service
        .jobs
        .submit(diskora_server::storage::jobs::JobSpec {
            kind: diskora_server::storage::ops::BACKUP_RESTORE,
            resource: "backup".into(),
            payload: json!({ "manifest": manifest_path }),
            actor: "test",
            correlation_id: &Uuid::new_v4().to_string(),
            idempotency_key: None,
            not_before: None,
        })
        .await
        .unwrap();
    let id = match rerun {
        diskora_server::storage::jobs::Submitted::Created(j)
        | diskora_server::storage::jobs::Submitted::Replayed(j) => j.id,
    };
    let job = restored.wait(&id.to_string()).await;
    assert_eq!(job["state"], "succeeded", "{job}");
    assert_eq!(job["result"]["already_present"], 2);
}
