//! System-disk storage against the in-memory helper backend: images, private
//! client volumes, verified detach, snapshots, admission control and
//! reconciliation. The fake enforces the helper's rules and holds real bytes,
//! so isolation and "base unchanged" are checked on data, not on flags.

mod common;

use std::sync::Arc;

use axum::http::{Method, StatusCode};
use axum::Router;
use diskora_server::api::{admin_router, AdminState, BootReadiness};
use diskora_server::auth::AdminToken;
use diskora_server::boot::{boot_router, BootService};
use diskora_server::config::StorageConfig;
use diskora_server::db::ClientStore;
use diskora_server::mac::MacAddress;
use diskora_server::storage::catalog::{SessionState, VersionState};
use diskora_server::storage::StorageService;
use diskora_storage::fake::FakeStorage;
use diskora_storage::{blake3_hex, ErrorCode, IqnPrefix, StorageClient, TargetName, VolumeName};
use serde_json::{json, Value};
use tokio::sync::watch;
use uuid::Uuid;

use common::{call, get, Lab, TOKEN};

const BASE: &str = "http://192.0.2.10:8080";
const IMAGE_BYTES: usize = 64 * 1024;

struct Rig {
    lab: Lab,
    fake: Arc<FakeStorage>,
    service: Arc<StorageService>,
    store: ClientStore,
    admin: Router,
    boot: Router,
    _shutdown: watch::Sender<bool>,
}

fn storage_config(retention: u32) -> StorageConfig {
    StorageConfig {
        helper_socket: "/run/diskora/helper.sock".into(),
        portal: "192.0.2.10:3260".parse().unwrap(),
        initiator_prefix: IqnPrefix::parse("iqn.2026-11.invalid.diskora").unwrap(),
        max_data_percent: 85.0,
        max_metadata_percent: 75.0,
        snapshot_retention: retention,
        job_workers: 2,
        bootstorm: Default::default(),
    }
}

impl Rig {
    async fn new() -> Self {
        Self::with_retention(7).await
    }

    async fn with_retention(retention: u32) -> Self {
        let lab = Lab::new();
        let fake = Arc::new(FakeStorage::new());
        Self::build(lab, fake, storage_config(retention)).await
    }

    async fn with_config(config: StorageConfig) -> Self {
        Self::build(Lab::new(), Arc::new(FakeStorage::new()), config).await
    }

    /// A fresh service on the same catalog and backend, as after a restart.
    async fn restart(self) -> Self {
        let Self {
            lab, fake, store, ..
        } = self;
        store.close().await;
        Self::build(lab, fake, storage_config(7)).await
    }

    async fn build(lab: Lab, fake: Arc<FakeStorage>, config: StorageConfig) -> Self {
        let store = lab.store().await;
        let service = StorageService::new(store.clone(), fake.clone(), config);
        service.recover_at_startup().await.unwrap();
        let (tx, rx) = watch::channel(false);
        service.spawn_workers(rx);
        let admin = admin_router(AdminState {
            store: store.clone(),
            token: Arc::new(AdminToken::new(TOKEN).unwrap()),
            boot: Arc::new(BootReadiness::Ready),
            storage: Some(service.clone()),
        });
        let boot = boot_router(Arc::new(
            BootService::new(store.clone(), BASE, None).with_storage(service.clone()),
        ));
        Self {
            lab,
            fake,
            service,
            store,
            admin,
            boot,
            _shutdown: tx,
        }
    }

    fn client(&self) -> StorageClient {
        StorageClient::new(self.fake.clone())
    }

    async fn api(&self, method: Method, uri: &str, body: Option<Value>) -> common::Reply {
        call(&self.admin, method, uri, Some(TOKEN), body).await
    }

    /// Submits a job and waits for it to finish.
    async fn job(&self, method: Method, uri: &str, body: Option<Value>) -> Value {
        let reply = self.api(method, uri, body).await;
        assert_eq!(
            reply.status,
            StatusCode::ACCEPTED,
            "{uri}: {}",
            reply.text()
        );
        self.wait(reply.json()["id"].as_str().unwrap()).await
    }

    async fn wait(&self, id: &str) -> Value {
        for _ in 0..40 {
            let reply = get(
                &self.admin,
                &format!("/api/v1/jobs/{id}?wait=5"),
                Some(TOKEN),
            )
            .await;
            assert_eq!(reply.status, StatusCode::OK, "{}", reply.text());
            let job = reply.json();
            if ["succeeded", "failed", "cancelled"].contains(&job["state"].as_str().unwrap()) {
                return job;
            }
        }
        panic!("job {id} did not finish");
    }

    fn source(&self, name: &str, fill: u8) -> (std::path::PathBuf, Vec<u8>) {
        let mut bytes = vec![fill; IMAGE_BYTES];
        bytes[510] = 0x55;
        bytes[511] = 0xAA;
        let path = self.lab.path(name);
        std::fs::write(&path, &bytes).unwrap();
        (path, bytes)
    }

    async fn create_image(&self, name: &str) -> Value {
        let reply = self
            .api(
                Method::POST,
                "/api/v1/images",
                Some(json!({ "name": name })),
            )
            .await;
        assert_eq!(reply.status, StatusCode::CREATED, "{}", reply.text());
        reply.json()
    }

    /// Imports a raw source filled with `fill`; returns the finished job.
    async fn import(&self, image: &str, fill: u8) -> (Value, Vec<u8>) {
        let (path, bytes) = self.source(&format!("{image}-{fill}.img"), fill);
        let job = self
            .job(
                Method::POST,
                "/api/v1/images/import",
                Some(json!({ "image": image, "path": path, "format": "raw" })),
            )
            .await;
        (job, bytes)
    }

    async fn publish(&self, image: &str, version: i64) -> Value {
        self.job(
            Method::POST,
            &format!("/api/v1/images/{image}/publish"),
            Some(json!({ "version": version })),
        )
        .await
    }

    /// An image with version 1 imported and published.
    async fn published_image(&self, name: &str, fill: u8) -> Vec<u8> {
        self.create_image(name).await;
        let (job, bytes) = self.import(name, fill).await;
        assert_eq!(job["state"], "succeeded", "{job}");
        let job = self.publish(name, 1).await;
        assert_eq!(job["state"], "succeeded", "{job}");
        bytes
    }

    /// Discovers, enrolls and assigns a client; returns its id.
    async fn system_disk_client(&self, mac: &str, image: &str, writeback: &str) -> Uuid {
        let client = self
            .store
            .discover(MacAddress::parse(mac).unwrap())
            .await
            .unwrap();
        self.store.enroll(client.id).await.unwrap();
        let reply = self
            .api(
                Method::PUT,
                &format!("/api/v1/clients/{}/assignment", client.id),
                Some(json!({ "profile": "system-disk", "image": image, "writeback": writeback })),
            )
            .await;
        assert_eq!(reply.status, StatusCode::OK, "{}", reply.text());
        client.id
    }

    async fn boot(&self, mac: &str) -> common::Reply {
        get(&self.boot, &format!("/boot/v1/clients/{mac}.ipxe"), None).await
    }

    async fn session(&self, client: Uuid) -> Option<diskora_server::storage::catalog::Session> {
        self.service.catalog.live_session(client).await.unwrap()
    }

    async fn version_volume(&self, image: &str, number: i64) -> VolumeName {
        let image = self.service.catalog.image(image).await.unwrap().unwrap();
        let v = self
            .service
            .catalog
            .version_by_number(image.id, number)
            .await
            .unwrap()
            .unwrap();
        VolumeName::parse(&v.volume_name).unwrap()
    }

    async fn published_number(&self, image: &str) -> Option<i64> {
        let image = self.service.catalog.image(image).await.unwrap().unwrap();
        let id = image.published_version_id?;
        Some(
            self.service
                .catalog
                .version(id)
                .await
                .unwrap()
                .unwrap()
                .number,
        )
    }
}

fn target_of(session: &diskora_server::storage::catalog::Session) -> TargetName {
    TargetName::parse(&session.target_name).unwrap()
}

fn volume_of(session: &diskora_server::storage::catalog::Session) -> VolumeName {
    VolumeName::parse(&session.volume_name).unwrap()
}

const MAC_A: &str = "52:54:00:aa:00:01";
const MAC_B: &str = "52:54:00:aa:00:02";

#[tokio::test]
async fn import_validates_a_protected_base_and_publish_moves_the_pointer() {
    let rig = Rig::new().await;
    rig.create_image("win11").await;
    let (job, bytes) = rig.import("win11", 7).await;
    assert_eq!(job["state"], "succeeded", "{job}");
    assert_eq!(job["result"]["blake3"], blake3_hex(&bytes));
    assert_eq!(job["result"]["partition_layout"], "mbr");
    assert_eq!(job["progress_done"], IMAGE_BYTES);

    let name = rig.version_volume("win11", 1).await;
    let base = rig
        .client()
        .volume_list()
        .await
        .unwrap()
        .into_iter()
        .find(|v| v.name == name)
        .unwrap();
    assert!(base.read_only, "a validated base is protected");
    assert_eq!(rig.published_number("win11").await, None);

    let job = rig.publish("win11", 1).await;
    assert_eq!(job["state"], "succeeded", "{job}");
    assert_eq!(rig.published_number("win11").await, Some(1));
    let view = get(&rig.admin, "/api/v1/images/win11", Some(TOKEN))
        .await
        .json();
    assert_eq!(view["published_version"], 1);
    assert_eq!(view["versions"][0]["state"], "published");
}

#[tokio::test]
async fn failed_import_preserves_the_published_pointer() {
    let rig = Rig::new().await;
    rig.published_image("win11", 1).await;
    rig.fake.fail_next("volume_import", ErrorCode::Backend);
    let (job, _) = rig.import("win11", 2).await;
    assert_eq!(job["state"], "failed");
    assert_eq!(job["error_code"], "backend_failed");
    assert_eq!(rig.published_number("win11").await, Some(1));

    let image = rig.service.catalog.image("win11").await.unwrap().unwrap();
    let v2 = rig
        .service
        .catalog
        .version_by_number(image.id, 2)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(v2.state, VersionState::Retired);
    assert!(v2.retired_reason.unwrap().contains("import failed"));
    let name = VolumeName::parse(&v2.volume_name).unwrap();
    assert!(
        !rig.fake.volume_names().contains(&name),
        "the draft volume was removed"
    );
    assert!(rig.service.orphans().await.unwrap().is_empty());

    // A source outside what the helper may read never creates a draft.
    let reply = rig
        .api(
            Method::POST,
            "/api/v1/images/import",
            Some(json!({ "image": "win11", "path": "relative.img", "format": "raw" })),
        )
        .await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn job_requests_replay_by_idempotency_key() {
    let rig = Rig::new().await;
    rig.create_image("win11").await;
    let (path, _) = rig.source("a.img", 3);
    let send = |path: std::path::PathBuf, key: &'static str| {
        let admin = rig.admin.clone();
        async move {
            let request = axum::http::Request::builder()
                .method(Method::POST)
                .uri("/api/v1/images/import")
                .header("authorization", format!("Bearer {TOKEN}"))
                .header("content-type", "application/json")
                .header("idempotency-key", key)
                .header("x-correlation-id", "req-42")
                .body(axum::body::Body::from(
                    json!({ "image": "win11", "path": path, "format": "raw" }).to_string(),
                ))
                .unwrap();
            let response = tower::ServiceExt::oneshot(admin, request).await.unwrap();
            let status = response.status();
            let replayed = response.headers().get("idempotent-replayed").is_some();
            let correlation = response
                .headers()
                .get("x-correlation-id")
                .map(|v| v.to_str().unwrap().to_owned())
                .unwrap_or_default();
            let body = http_body_util::BodyExt::collect(response.into_body())
                .await
                .unwrap()
                .to_bytes();
            let json: Value = serde_json::from_slice(&body).unwrap();
            (status, replayed, correlation, json)
        }
    };
    let (status, replayed, correlation, first) = send(path.clone(), "k1").await;
    assert_eq!(
        (status, replayed, correlation.as_str()),
        (StatusCode::ACCEPTED, false, "req-42")
    );
    let (status, replayed, _, again) = send(path.clone(), "k1").await;
    assert_eq!((status, replayed), (StatusCode::ACCEPTED, true));
    assert_eq!(first["id"], again["id"]);

    let (other, _) = rig.source("b.img", 4);
    let (status, _, _, body) = send(other, "k1").await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["error"]["code"], "idempotency_conflict");

    let job = rig.wait(first["id"].as_str().unwrap()).await;
    assert_eq!(job["state"], "succeeded");
    let image = rig.service.catalog.image("win11").await.unwrap().unwrap();
    assert_eq!(
        rig.service.catalog.versions(image.id).await.unwrap().len(),
        1
    );
    let trail = get(
        &rig.admin,
        "/api/v1/audit?correlation_id=req-42",
        Some(TOKEN),
    )
    .await
    .json();
    let actions: Vec<&str> = trail["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["action"].as_str().unwrap())
        .collect();
    assert!(actions.contains(&"image.import"), "{actions:?}");
    assert!(actions.contains(&"version.import"), "{actions:?}");
}

#[tokio::test]
async fn pool_thresholds_stop_new_allocations() {
    let rig = Rig::new().await;
    rig.published_image("win11", 1).await;
    let client = rig.system_disk_client(MAC_A, "win11", "persistent").await;

    for (data, metadata) in [(85.0, 10.0), (10.0, 75.0)] {
        rig.fake.set_usage(data, metadata);
        let (job, _) = rig.import("win11", 9).await;
        assert_eq!(job["state"], "failed");
        assert_eq!(job["error_code"], "pool_full");
        let reply = rig.boot(MAC_A).await;
        assert_eq!(
            reply.status,
            StatusCode::SERVICE_UNAVAILABLE,
            "{}",
            reply.text()
        );
        assert!(reply.text().contains("exit"));
        assert!(
            rig.session(client).await.is_none(),
            "no session past a threshold"
        );
        let status = get(&rig.admin, "/api/v1/storage", Some(TOKEN)).await.json();
        assert_eq!(status["admitting"], false);
    }

    rig.fake.set_usage(10.0, 10.0);
    assert_eq!(rig.boot(MAC_A).await.status, StatusCode::OK);
    assert!(rig.session(client).await.is_some());
}

#[tokio::test]
async fn persistent_system_disk_boots_and_keeps_writes() {
    let rig = Rig::new().await;
    let base = rig.published_image("win11", 5).await;
    let client = rig.system_disk_client(MAC_A, "win11", "persistent").await;

    let reply = rig.boot(MAC_A).await;
    assert_eq!(reply.status, StatusCode::OK);
    let script = reply.text();
    let session = rig.session(client).await.unwrap();
    let target_iqn = session.target_iqn.clone().unwrap();
    assert!(
        script.contains("set initiator-iqn iqn.2026-11.invalid.diskora:client-525400aa0001"),
        "{script}"
    );
    assert!(
        script.contains("set username client-525400aa0001"),
        "{script}"
    );
    assert!(
        script.contains(&format!(
            "sanboot --keep iscsi:192.0.2.10::::{target_iqn} || goto failed"
        )),
        "{script}"
    );
    let chap = rig.fake.chap_of(&target_of(&session)).unwrap();
    assert!(script.contains(&format!("set password {}\n", chap.secret())));
    assert_eq!(reply.headers["cache-control"], "no-store");
    assert_eq!(session.state, SessionState::Ready);
    assert_eq!(session.boot_count, 1);

    let volume = volume_of(&session);
    rig.fake.set_logged_in(&target_of(&session), true);
    rig.fake.guest_write(&volume, 4096, b"saved game").unwrap();
    rig.fake.set_logged_in(&target_of(&session), false);

    rig.boot(MAC_A).await;
    let again = rig.session(client).await.unwrap();
    assert_eq!(
        again.id, session.id,
        "a persistent session survives reboots"
    );
    assert_eq!(again.boot_count, 2);
    let data = rig.fake.volume_bytes(&volume).unwrap();
    assert_eq!(&data[4096..4106], b"saved game");
    let base_now = rig
        .fake
        .volume_bytes(&rig.version_volume("win11", 1).await)
        .unwrap();
    assert_eq!(base_now, base, "the base is unchanged");
}

#[tokio::test]
async fn publication_keeps_active_sessions_pinned() {
    let rig = Rig::new().await;
    rig.published_image("win11", 1).await;
    let keeper = rig.system_disk_client(MAC_A, "win11", "persistent").await;
    let fresh = rig.system_disk_client(MAC_B, "win11", "disposable").await;
    rig.boot(MAC_A).await;
    rig.boot(MAC_B).await;
    let v1 = rig.session(keeper).await.unwrap().version_id;

    let (job, _) = rig.import("win11", 2).await;
    assert_eq!(job["state"], "succeeded", "{job}");
    rig.publish("win11", 2).await;

    rig.boot(MAC_A).await;
    assert_eq!(
        rig.session(keeper).await.unwrap().version_id,
        v1,
        "pinned to v1"
    );
    rig.boot(MAC_B).await;
    let disposable = rig.session(fresh).await.unwrap();
    assert_ne!(
        disposable.version_id, v1,
        "a new disposable session takes v2"
    );

    // An explicit pin wins over the pointer.
    let reply = rig
        .api(
            Method::PUT,
            &format!("/api/v1/clients/{fresh}/assignment"),
            Some(json!({ "profile": "system-disk", "image": "win11", "version": 1, "writeback": "disposable" })),
        )
        .await;
    assert_eq!(reply.status, StatusCode::OK);
    rig.boot(MAC_B).await;
    assert_eq!(rig.session(fresh).await.unwrap().version_id, v1);
}

#[tokio::test]
async fn disposable_writes_are_discarded_after_verified_detach() {
    let rig = Rig::new().await;
    let base = rig.published_image("win11", 3).await;
    let client = rig.system_disk_client(MAC_A, "win11", "disposable").await;
    rig.boot(MAC_A).await;
    let first = rig.session(client).await.unwrap();
    rig.fake.set_logged_in(&target_of(&first), true);
    rig.fake
        .guest_write(&volume_of(&first), 0, b"scratch")
        .unwrap();

    // Still logged in (the old OS's session has not timed out): wait, retry.
    let reply = rig.boot(MAC_A).await;
    assert_eq!(reply.status, StatusCode::OK);
    let script = reply.text();
    let sleep: u32 = script
        .lines()
        .find_map(|l| l.strip_prefix("sleep "))
        .expect("a retry script sleeps")
        .parse()
        .unwrap();
    assert!(
        (10..=15).contains(&sleep),
        "retry_seconds plus per-MAC jitter: {script}"
    );
    assert!(script.contains(&format!(
        "chain --autofree --replace {BASE}/boot/v1/clients/{MAC_A}.ipxe"
    )));
    let same = rig.session(client).await.unwrap();
    assert_eq!(same.id, first.id);
    assert_eq!(
        &rig.fake.volume_bytes(&volume_of(&first)).unwrap()[..7],
        b"scratch"
    );

    rig.fake.set_logged_in(&target_of(&first), false);
    rig.boot(MAC_A).await;
    let second = rig.session(client).await.unwrap();
    assert_ne!(second.id, first.id);
    assert!(!rig.fake.volume_names().contains(&volume_of(&first)));
    assert_eq!(rig.fake.volume_bytes(&volume_of(&second)).unwrap(), base);
}

#[tokio::test]
async fn reset_waits_for_verified_detach() {
    let rig = Rig::new().await;
    rig.published_image("win11", 1).await;
    let client = rig.system_disk_client(MAC_A, "win11", "persistent").await;
    rig.boot(MAC_A).await;
    let session = rig.session(client).await.unwrap();
    rig.fake.set_logged_in(&target_of(&session), true);

    let job = rig
        .job(
            Method::POST,
            &format!("/api/v1/clients/{client}/reset"),
            None,
        )
        .await;
    assert_eq!(job["state"], "failed");
    assert_eq!(job["error_code"], "session_attached");
    let still = rig.session(client).await.unwrap();
    assert_eq!(still.state, SessionState::Ready);
    assert!(rig.fake.volume_names().contains(&volume_of(&session)));
    assert!(
        rig.fake.target_for(&volume_of(&session)).is_some(),
        "export restored"
    );

    rig.fake.set_logged_in(&target_of(&session), false);
    let job = rig
        .job(
            Method::POST,
            &format!("/api/v1/clients/{client}/reset"),
            None,
        )
        .await;
    assert_eq!(job["state"], "succeeded", "{job}");
    assert_eq!(job["result"]["reset"], true);
    assert!(rig.session(client).await.is_none());
    assert!(!rig.fake.volume_names().contains(&volume_of(&session)));
    assert!(rig.fake.targets().is_empty());
}

#[tokio::test]
async fn clients_are_isolated_and_bases_stay_unchanged() {
    let rig = Rig::new().await;
    let base = rig.published_image("win11", 1).await;
    let a = rig.system_disk_client(MAC_A, "win11", "persistent").await;
    let b = rig.system_disk_client(MAC_B, "win11", "persistent").await;
    rig.boot(MAC_A).await;
    rig.boot(MAC_B).await;
    let (sa, sb) = (rig.session(a).await.unwrap(), rig.session(b).await.unwrap());
    assert_ne!(sa.volume_name, sb.volume_name);
    assert_ne!(sa.initiator_iqn, sb.initiator_iqn);
    assert_ne!(sa.chap_user, sb.chap_user);
    for (s, text) in [(&sa, b"client A"), (&sb, b"client B")] {
        rig.fake.set_logged_in(&target_of(s), true);
        rig.fake.guest_write(&volume_of(s), 100, text).unwrap();
    }
    assert_eq!(
        &rig.fake.volume_bytes(&volume_of(&sa)).unwrap()[100..108],
        b"client A"
    );
    assert_eq!(
        &rig.fake.volume_bytes(&volume_of(&sb)).unwrap()[100..108],
        b"client B"
    );
    let base_name = rig.version_volume("win11", 1).await;
    assert_eq!(rig.fake.volume_bytes(&base_name).unwrap(), base);
    // Each export lists exactly its own client's initiator.
    for t in rig.fake.targets() {
        assert_eq!(t.initiators.len(), 1);
    }
}

#[tokio::test]
async fn snapshots_are_retained_and_restored() {
    let rig = Rig::with_retention(2).await;
    rig.published_image("win11", 1).await;
    let client = rig.system_disk_client(MAC_A, "win11", "persistent").await;
    rig.boot(MAC_A).await;
    let session = rig.session(client).await.unwrap();
    rig.fake.set_logged_in(&target_of(&session), true);
    let snapshots = format!("/api/v1/clients/{client}/snapshots");

    rig.fake
        .guest_write(&volume_of(&session), 0, b"state-1")
        .unwrap();
    let kept = rig
        .job(
            Method::POST,
            &snapshots,
            Some(json!({ "label": "before update", "keep": true })),
        )
        .await;
    assert_eq!(kept["state"], "succeeded", "{kept}");
    assert_eq!(kept["result"]["consistency"], "crash-consistent");
    let mut ids = Vec::new();
    for n in 2..=4 {
        rig.fake
            .guest_write(&volume_of(&session), 0, format!("state-{n}").as_bytes())
            .unwrap();
        let job = rig.job(Method::POST, &snapshots, None).await;
        assert_eq!(job["state"], "succeeded", "{job}");
        ids.push(job["result"]["snapshot_id"].as_str().unwrap().to_owned());
    }
    let list = get(&rig.admin, &snapshots, Some(TOKEN)).await.json();
    let live: Vec<&str> = list["snapshots"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["id"].as_str().unwrap())
        .collect();
    assert_eq!(live.len(), 3, "keep + the newest two: {live:?}");
    assert!(live.contains(&kept["result"]["snapshot_id"].as_str().unwrap()));
    assert!(
        !live.contains(&ids[0].as_str()),
        "the oldest unkept snapshot was pruned"
    );

    // Restore needs the client detached, then replaces the session.
    let restore = format!("/api/v1/clients/{client}/restore");
    let body = json!({ "snapshot": kept["result"]["snapshot_id"] });
    let job = rig.job(Method::POST, &restore, Some(body.clone())).await;
    assert_eq!(job["error_code"], "session_attached");
    rig.fake.set_logged_in(&target_of(&session), false);
    let job = rig.job(Method::POST, &restore, Some(body)).await;
    assert_eq!(job["state"], "succeeded", "{job}");
    let restored = rig.session(client).await.unwrap();
    assert_ne!(restored.id, session.id);
    assert_eq!(
        restored.restored_from.unwrap().to_string(),
        kept["result"]["snapshot_id"]
    );
    assert_eq!(
        &rig.fake.volume_bytes(&volume_of(&restored)).unwrap()[..7],
        b"state-1"
    );

    let job = rig
        .job(Method::DELETE, &format!("{snapshots}/{}", ids[2]), None)
        .await;
    assert_eq!(job["state"], "succeeded", "{job}");
    assert_eq!(
        get(&rig.admin, &snapshots, Some(TOKEN)).await.json()["snapshots"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
}

#[tokio::test]
async fn maintenance_session_promotes_to_a_new_version() {
    let rig = Rig::new().await;
    let base = rig.published_image("win11", 1).await;
    let client = rig.system_disk_client(MAC_A, "win11", "maintenance").await;
    rig.boot(MAC_A).await;
    let session = rig.session(client).await.unwrap();
    rig.fake.set_logged_in(&target_of(&session), true);
    rig.fake
        .guest_write(&volume_of(&session), 2048, b"patched")
        .unwrap();

    // A second maintenance session of the same version is refused.
    let other = rig.system_disk_client(MAC_B, "win11", "maintenance").await;
    let reply = rig.boot(MAC_B).await;
    assert!(reply.text().contains("cannot boot"), "{}", reply.text());
    assert!(rig.session(other).await.is_none());

    let promote = format!("/api/v1/clients/{client}/promote");
    let job = rig.job(Method::POST, &promote, None).await;
    assert_eq!(job["error_code"], "session_attached");
    rig.fake.set_logged_in(&target_of(&session), false);
    let job = rig
        .job(Method::POST, &promote, Some(json!({ "note": "KB update" })))
        .await;
    assert_eq!(job["state"], "succeeded", "{job}");
    assert_eq!(job["result"]["number"], 2);

    let image = rig.service.catalog.image("win11").await.unwrap().unwrap();
    let v2 = rig
        .service
        .catalog
        .version_by_number(image.id, 2)
        .await
        .unwrap()
        .unwrap();
    let v1 = rig
        .service
        .catalog
        .version_by_number(image.id, 1)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(v2.state, VersionState::Validated);
    assert_eq!(v2.parent_version_id, Some(v1.id));
    assert_eq!(v2.note.as_deref(), Some("KB update"));
    let v2_bytes = rig
        .fake
        .volume_bytes(&VolumeName::parse(&v2.volume_name).unwrap())
        .unwrap();
    assert_eq!(&v2_bytes[2048..2055], b"patched");
    assert_eq!(v2.blake3.as_deref(), Some(blake3_hex(&v2_bytes).as_str()));
    assert_eq!(
        rig.fake
            .volume_bytes(&VolumeName::parse(&v1.volume_name).unwrap())
            .unwrap(),
        base
    );
    assert!(rig.session(client).await.is_none());
    assert_eq!(
        rig.published_number("win11").await,
        Some(1),
        "promotion does not publish"
    );
    assert_eq!(rig.publish("win11", 2).await["state"], "succeeded");
}

#[tokio::test]
async fn referenced_versions_cannot_be_retired() {
    let rig = Rig::new().await;
    rig.published_image("win11", 1).await;
    rig.import("win11", 2).await;
    let reply = rig
        .api(Method::POST, "/api/v1/images/win11/versions/1/retire", None)
        .await;
    assert_eq!(reply.status, StatusCode::CONFLICT);
    assert_eq!(reply.json()["error"]["code"], "version_in_use");

    let client = rig.system_disk_client(MAC_A, "win11", "persistent").await;
    rig.publish("win11", 2).await;
    rig.boot(MAC_A).await;
    let reply = rig
        .api(Method::POST, "/api/v1/images/win11/versions/2/retire", None)
        .await;
    assert_eq!(reply.status, StatusCode::CONFLICT, "published and in use");

    // v1 is no longer published and nothing uses it.
    let v1 = rig.version_volume("win11", 1).await;
    let job = rig
        .job(Method::POST, "/api/v1/images/win11/versions/1/retire", None)
        .await;
    assert_eq!(job["state"], "succeeded", "{job}");
    assert!(!rig.fake.volume_names().contains(&v1));
    assert!(rig.session(client).await.is_some());
}

#[tokio::test]
async fn export_writes_a_verified_raw_copy() {
    let rig = Rig::new().await;
    let base = rig.published_image("win11", 6).await;
    let out = rig.lab.path("win11-v1.raw");
    let job = rig
        .job(
            Method::POST,
            "/api/v1/images/win11/versions/1/export",
            Some(json!({ "path": out })),
        )
        .await;
    assert_eq!(job["state"], "succeeded", "{job}");
    assert_eq!(job["result"]["blake3"], blake3_hex(&base));
    assert_eq!(std::fs::read(&out).unwrap(), base);
}

#[tokio::test]
async fn reconciliation_settles_interrupted_work() {
    let rig = Rig::new().await;
    rig.published_image("win11", 1).await;
    let client = rig.system_disk_client(MAC_A, "win11", "persistent").await;

    // The helper goes away mid-boot: nothing is created, the boot fails
    // closed, and the next boot provisions normally.
    rig.fake.set_available(false);
    assert_eq!(
        rig.boot(MAC_A).await.status,
        StatusCode::SERVICE_UNAVAILABLE
    );
    rig.fake.set_available(true);
    assert_eq!(rig.boot(MAC_A).await.status, StatusCode::OK);
    let session = rig.session(client).await.unwrap();

    // The private volume disappears behind Diskora's back: unknown, never
    // silently re-created.
    rig.fake.set_logged_in(&target_of(&session), false);
    rig.client()
        .target_remove(&target_of(&session))
        .await
        .unwrap();
    rig.client()
        .volume_remove(&session.volume_ref().unwrap().unwrap())
        .await
        .unwrap();
    let report = rig
        .api(Method::POST, "/api/v1/storage/reconcile", None)
        .await
        .json();
    assert_eq!(report["sessions_unknown"][0], session.id.to_string());
    let reply = rig.boot(MAC_A).await;
    assert_eq!(reply.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        rig.session(client).await.unwrap().state,
        SessionState::Unknown
    );
    let reply = rig
        .api(
            Method::POST,
            &format!("/api/v1/sessions/{}/recover", session.id),
            Some(json!({ "action": "forget" })),
        )
        .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.text());
    assert_eq!(rig.boot(MAC_A).await.status, StatusCode::OK);

    // A crash between recording an import and creating its volume, and a job
    // left running: both are settled at the next start.
    let image = rig.service.catalog.image("win11").await.unwrap().unwrap();
    let draft = rig
        .service
        .catalog
        .insert_draft(
            image.id,
            diskora_server::storage::catalog::SourceKind::Raw,
            None,
            None,
            None,
            None,
        )
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO jobs (id, kind, state, actor, correlation_id, fingerprint, resource, payload, started_at) \
         VALUES (?1, 'image.import', 'running', 'admin-token', 'c', 'f', ?2, '{}', 'now')",
    )
    .bind(Uuid::new_v4().to_string())
    .bind(format!("image:{}", image.id))
    .execute(rig.store.pool())
    .await
    .unwrap();
    let rig = rig.restart().await;
    let draft = rig
        .service
        .catalog
        .version(draft.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(draft.state, VersionState::Retired);
    let jobs = get(&rig.admin, "/api/v1/jobs", Some(TOKEN)).await.json();
    assert!(jobs["jobs"]
        .as_array()
        .unwrap()
        .iter()
        .any(|j| j["error_code"] == "interrupted"));
    // The surviving session reconciles as ready after the restart.
    assert_eq!(
        rig.session(client).await.unwrap().state,
        SessionState::Ready
    );
}

#[tokio::test]
async fn chap_secrets_never_leave_the_boot_script() {
    let rig = Rig::new().await;
    rig.published_image("win11", 1).await;
    let client = rig.system_disk_client(MAC_A, "win11", "persistent").await;
    let mut events = rig.service.subscribe();
    rig.boot(MAC_A).await;
    let session = rig.session(client).await.unwrap();
    let secret = rig
        .fake
        .chap_of(&target_of(&session))
        .unwrap()
        .secret()
        .to_owned();
    assert_eq!(secret, session.chap_secret);

    for uri in [
        "/api/v1/sessions".to_owned(),
        format!("/api/v1/clients/{client}/session"),
        "/api/v1/clients".to_owned(),
        "/api/v1/jobs".to_owned(),
        "/api/v1/audit".to_owned(),
        "/api/v1/storage/orphans".to_owned(),
    ] {
        let reply = get(&rig.admin, &uri, Some(TOKEN)).await;
        assert_eq!(reply.status, StatusCode::OK, "{uri}");
        assert!(
            !reply.text().contains(&secret),
            "{uri} leaked the CHAP secret"
        );
    }
    let view = get(
        &rig.admin,
        &format!("/api/v1/clients/{client}/session"),
        Some(TOKEN),
    )
    .await
    .json();
    assert_eq!(view["session"]["chap_user"], "client-525400aa0001");
    assert!(view["session"].get("chap_secret").is_none());
    while let Ok(event) = events.try_recv() {
        assert!(!serde_json::to_string(&event).unwrap().contains(&secret));
    }
}

#[tokio::test]
async fn system_disk_assignment_rules() {
    let rig = Rig::new().await;
    rig.published_image("win11", 1).await;
    let c = rig
        .store
        .discover(MacAddress::parse(MAC_A).unwrap())
        .await
        .unwrap();
    rig.store.enroll(c.id).await.unwrap();
    let uri = format!("/api/v1/clients/{}/assignment", c.id);
    for (body, status, code) in [
        (
            json!({ "profile": "system-disk", "image": "win11" }),
            StatusCode::BAD_REQUEST,
            "invalid_request",
        ),
        (
            json!({ "profile": "system-disk", "image": "nope", "writeback": "persistent" }),
            StatusCode::NOT_FOUND,
            "image_not_found",
        ),
        (
            json!({ "profile": "system-disk", "image": "win11", "version": 9, "writeback": "persistent" }),
            StatusCode::NOT_FOUND,
            "version_not_found",
        ),
        (
            json!({ "profile": "system-disk", "image": "win11", "writeback": "sometimes" }),
            StatusCode::BAD_REQUEST,
            "invalid_request",
        ),
        (
            json!({ "profile": "linux-diagnostic", "image": "win11" }),
            StatusCode::BAD_REQUEST,
            "invalid_request",
        ),
    ] {
        let reply = rig.api(Method::PUT, &uri, Some(body.clone())).await;
        assert_eq!(reply.status, status, "{body}: {}", reply.text());
        assert_eq!(reply.json()["error"]["code"], code, "{body}");
    }
    assert_eq!(rig.store.get(c.id).await.unwrap().unwrap().profile, None);

    // Without [storage], system-disk is refused and storage routes are 503.
    let lab = Lab::new();
    let plain = common::admin(lab.store().await);
    let d = lab
        .store()
        .await
        .discover(MacAddress::parse(MAC_B).unwrap())
        .await
        .unwrap();
    lab.store().await.enroll(d.id).await.unwrap();
    let reply = call(
        &plain,
        Method::PUT,
        &format!("/api/v1/clients/{}/assignment", d.id),
        Some(TOKEN),
        Some(json!({ "profile": "system-disk", "image": "win11", "writeback": "persistent" })),
    )
    .await;
    assert_eq!(reply.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(reply.json()["error"]["code"], "storage_disabled");
    assert_eq!(
        get(&plain, "/api/v1/images", Some(TOKEN)).await.status,
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(
        get(&plain, "/api/v1/images", None).await.status,
        StatusCode::UNAUTHORIZED
    );
}

#[tokio::test]
async fn readiness_reports_the_helper() {
    let rig = Rig::new().await;
    let reply = get(&rig.admin, "/api/v1/health", Some(TOKEN)).await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply.json()["storage"], "ok");
    rig.fake.set_available(false);
    let reply = get(&rig.admin, "/api/v1/health", Some(TOKEN)).await;
    assert_eq!(reply.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(reply.json()["storage"], "unavailable");
}

#[tokio::test]
async fn reconcile_finishes_removing_a_failed_imports_volume() {
    let rig = Rig::new().await;
    rig.published_image("win11", 1).await;
    // The import fails, and so does the cleanup that follows it.
    rig.fake.fail_next("volume_import", ErrorCode::Backend);
    rig.fake.fail_next("volume_remove", ErrorCode::Backend);
    let (job, _) = rig.import("win11", 2).await;
    assert_eq!(job["state"], "failed");
    let image = rig.service.catalog.image("win11").await.unwrap().unwrap();
    let v2 = rig
        .service
        .catalog
        .version_by_number(image.id, 2)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(v2.state, VersionState::Retired);
    assert!(
        v2.volume_uuid.is_some(),
        "the leftover volume is still accounted for"
    );
    let name = VolumeName::parse(&v2.volume_name).unwrap();
    assert!(rig.fake.volume_names().contains(&name));

    rig.api(Method::POST, "/api/v1/storage/reconcile", None)
        .await;
    assert!(
        !rig.fake.volume_names().contains(&name),
        "reconcile removed it"
    );
    let v2 = rig.service.catalog.version(v2.id).await.unwrap().unwrap();
    assert!(v2.volume_uuid.is_none());
    assert_eq!(rig.published_number("win11").await, Some(1));
    assert!(rig.service.orphans().await.unwrap().is_empty());
}

#[tokio::test]
async fn boot_storm_admits_in_bounded_fair_waves() {
    let mut config = storage_config(7);
    config.bootstorm.max_booting = 2;
    config.bootstorm.boot_window_seconds = 1;
    let rig = Rig::with_config(config).await;
    rig.published_image("win11", 1).await;
    let macs = [
        "52:54:00:bb:00:01",
        "52:54:00:bb:00:02",
        "52:54:00:bb:00:03",
        "52:54:00:bb:00:04",
    ];
    let mut ids = Vec::new();
    for mac in macs {
        ids.push(rig.system_disk_client(mac, "win11", "persistent").await);
    }
    let sanboots = |script: &str| script.contains("sanboot --keep");

    // Everyone powers on together: two are admitted, two wait in order.
    for mac in &macs[..2] {
        assert!(sanboots(&rig.boot(mac).await.text()));
    }
    for (i, mac) in macs[2..].iter().enumerate() {
        let script = rig.boot(mac).await.text();
        assert!(!sanboots(&script), "{script}");
        assert!(
            script.contains(&format!("this client is {} of", i + 1)),
            "{script}"
        );
        assert!(script.contains("chain --autofree --replace"), "{script}");
    }
    assert!(
        rig.session(ids[2]).await.is_none(),
        "a deferred client has no session yet"
    );
    let m = get(&rig.admin, "/api/v1/storage/metrics", Some(TOKEN))
        .await
        .json();
    assert_eq!(m["bootstorm"]["booting"], 2);
    assert_eq!(m["bootstorm"]["waiting"][0], ids[2].to_string());
    assert_eq!(m["bootstorm"]["waiting"][1], ids[3].to_string());
    assert_eq!(m["live_sessions"], 2);
    assert_eq!(m["prepare_ms"]["count"], 2);

    // A repeat request inside a boot window is not a new slot.
    assert!(sanboots(&rig.boot(macs[0]).await.text()));
    // The fourth client cannot overtake the third.
    assert!(!sanboots(&rig.boot(macs[3]).await.text()));

    // The first wave's windows end; the waiters get in, in order.
    tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
    assert!(sanboots(&rig.boot(macs[2]).await.text()));
    assert!(sanboots(&rig.boot(macs[3]).await.text()));
    let m = get(&rig.admin, "/api/v1/storage/metrics", Some(TOKEN))
        .await
        .json();
    assert_eq!(m["bootstorm"]["admitted_total"], 4);
    assert_eq!(m["bootstorm"]["waiting"].as_array().unwrap().len(), 0);
    assert!(m["bootstorm"]["wait_ms"]["max"].as_u64().unwrap() >= 1000);
}

#[tokio::test]
async fn a_refused_boot_frees_its_slot() {
    let mut config = storage_config(7);
    config.bootstorm.max_booting = 1;
    let rig = Rig::with_config(config).await;
    rig.published_image("win11", 1).await;
    rig.system_disk_client(MAC_A, "win11", "persistent").await;
    let b = rig.system_disk_client(MAC_B, "win11", "persistent").await;
    // A's boot fails on storage, so it never holds the only slot.
    rig.fake.set_available(false);
    assert_eq!(
        rig.boot(MAC_A).await.status,
        StatusCode::SERVICE_UNAVAILABLE
    );
    rig.fake.set_available(true);
    assert!(rig.boot(MAC_B).await.text().contains("sanboot --keep"));
    assert!(rig.session(b).await.is_some());
}

#[tokio::test]
async fn read_cache_attaches_writethrough_and_reports_hits() {
    let rig = Rig::new().await;
    let base = rig.published_image("win11", 1).await;
    let client = rig.system_disk_client(MAC_A, "win11", "persistent").await;
    rig.boot(MAC_A).await;

    let job = rig
        .job(Method::POST, "/api/v1/storage/cache/attach", None)
        .await;
    assert_eq!(job["state"], "succeeded", "{job}");
    assert_eq!(job["result"]["mode"], "writethrough");
    // Attaching again is a no-op, not a second cache.
    let job = rig
        .job(Method::POST, "/api/v1/storage/cache/attach", None)
        .await;
    assert_eq!(job["state"], "succeeded", "{job}");

    rig.fake.set_cache(true, 300, 100);
    let c = get(&rig.admin, "/api/v1/storage/cache", Some(TOKEN))
        .await
        .json();
    assert_eq!(c["attached"], true);
    assert_eq!(c["read_hit_ratio"], 0.75);
    let m = get(&rig.admin, "/api/v1/storage/metrics", Some(TOKEN))
        .await
        .json();
    assert_eq!(m["cache"]["read_hits"], 300);

    // Clients keep booting and writing with the cache in place, and bases
    // stay unchanged.
    let session = rig.session(client).await.unwrap();
    rig.fake.set_logged_in(&target_of(&session), true);
    rig.fake
        .guest_write(&volume_of(&session), 0, b"cached")
        .unwrap();
    rig.fake.set_logged_in(&target_of(&session), false);
    assert!(rig.boot(MAC_A).await.text().contains("sanboot --keep"));
    let base_name = rig.version_volume("win11", 1).await;
    assert_eq!(rig.fake.volume_bytes(&base_name).unwrap(), base);

    let job = rig
        .job(Method::POST, "/api/v1/storage/cache/detach", None)
        .await;
    assert_eq!(job["state"], "succeeded", "{job}");
    let c = get(&rig.admin, "/api/v1/storage/cache", Some(TOKEN))
        .await
        .json();
    assert_eq!(c["attached"], false);
    assert!(c["read_hit_ratio"].is_null());
    let trail = get(&rig.admin, "/api/v1/audit", Some(TOKEN)).await.text();
    assert!(trail.contains("cache.attach") && trail.contains("cache.detach"));

    rig.fake.set_cache(false, 0, 0);
    let reply = rig
        .api(Method::POST, "/api/v1/storage/cache/attach", None)
        .await;
    assert_eq!(reply.status, StatusCode::CONFLICT);
    assert_eq!(reply.json()["error"]["code"], "cache_not_configured");
}
