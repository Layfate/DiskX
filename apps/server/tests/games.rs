//! GameDisk and GameSync against the in-memory helper backend: shared game
//! bases exported as extra LUNs with private writes per client, version
//! pinning for clients that are still running, incremental staged updates,
//! scheduled promotion, rollback, maintenance promotion and reconciliation.
//! The fake holds real bytes and enforces the helper's LUN rules.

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
use diskora_server::storage::games::GameDisk;
use diskora_server::storage::StorageService;
use diskora_storage::fake::FakeStorage;
use diskora_storage::{IqnPrefix, StorageClient, TargetName, VolumeName};
use serde_json::{json, Value};
use tokio::sync::watch;
use uuid::Uuid;

use common::{call, get, Lab, TOKEN};

const BASE: &str = "http://192.0.2.10:8080";
const SYSTEM_BYTES: usize = 64 * 1024;
const BLOCK: usize = 64 * 1024;
const GAME_BYTES: usize = 8 * BLOCK;
const MAC_A: &str = "52:54:00:aa:10:01";
const MAC_B: &str = "52:54:00:aa:10:02";

struct Rig {
    lab: Lab,
    fake: Arc<FakeStorage>,
    service: Arc<StorageService>,
    store: ClientStore,
    admin: Router,
    boot: Router,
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
        let lab = Lab::new();
        let fake = Arc::new(FakeStorage::new());
        let store = lab.store().await;
        let service = StorageService::new(store.clone(), fake.clone(), storage_config());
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

    async fn submit(&self, method: Method, uri: &str, body: Option<Value>) -> Value {
        let reply = self.api(method, uri, body).await;
        assert_eq!(
            reply.status,
            StatusCode::ACCEPTED,
            "{uri}: {}",
            reply.text()
        );
        reply.json()
    }

    async fn job(&self, method: Method, uri: &str, body: Option<Value>) -> Value {
        let job = self.submit(method, uri, body).await;
        self.wait(job["id"].as_str().unwrap()).await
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

    fn file(&self, name: &str, bytes: &[u8]) -> std::path::PathBuf {
        let path = self.lab.path(name);
        std::fs::write(&path, bytes).unwrap();
        path
    }

    async fn image(&self, name: &str, kind: &str, bytes: &[u8]) {
        let reply = self
            .api(
                Method::POST,
                "/api/v1/images",
                Some(json!({ "name": name, "kind": kind })),
            )
            .await;
        assert_eq!(reply.status, StatusCode::CREATED, "{}", reply.text());
        assert_eq!(reply.json()["kind"], kind);
        self.import(name, bytes).await;
        let job = self.publish(name, 1).await;
        assert_eq!(job["state"], "succeeded", "{job}");
    }

    async fn import(&self, name: &str, bytes: &[u8]) -> Value {
        let path = self.file(&format!("{name}-{}.img", Uuid::new_v4().simple()), bytes);
        let job = self
            .job(
                Method::POST,
                "/api/v1/images/import",
                Some(json!({ "image": name, "path": path, "format": "raw" })),
            )
            .await;
        assert_eq!(job["state"], "succeeded", "{job}");
        job
    }

    async fn publish(&self, name: &str, version: i64) -> Value {
        self.job(
            Method::POST,
            &format!("/api/v1/images/{name}/publish"),
            Some(json!({ "version": version })),
        )
        .await
    }

    /// A system image and a game image, both with version 1 published.
    async fn with_images() -> (Self, Vec<u8>) {
        let rig = Self::new().await;
        let mut system = vec![0u8; SYSTEM_BYTES];
        system[510] = 0x55;
        system[511] = 0xAA;
        rig.image("win11", "system", &system).await;
        let game = game_bytes(1);
        rig.image("steam", "game", &game).await;
        (rig, game)
    }

    async fn system_disk_client(&self, mac: &str, writeback: &str) -> Uuid {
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
                Some(json!({ "profile": "system-disk", "image": "win11", "writeback": writeback })),
            )
            .await;
        assert_eq!(reply.status, StatusCode::OK, "{}", reply.text());
        client.id
    }

    async fn assign_game(&self, client: Uuid, game: &str, body: Value) -> common::Reply {
        self.api(
            Method::PUT,
            &format!("/api/v1/clients/{client}/games/{game}"),
            Some(body),
        )
        .await
    }

    async fn boot(&self, mac: &str) -> String {
        let reply = get(&self.boot, &format!("/boot/v1/clients/{mac}.ipxe"), None).await;
        assert_eq!(reply.status, StatusCode::OK, "{}", reply.text());
        reply.text()
    }

    async fn target(&self, client: Uuid) -> TargetName {
        let s = self
            .service
            .catalog
            .live_session(client)
            .await
            .unwrap()
            .unwrap();
        TargetName::parse(&s.target_name).unwrap()
    }

    async fn disks(&self, client: Uuid) -> Vec<GameDisk> {
        self.service.catalog.live_game_disks(client).await.unwrap()
    }

    async fn disk(&self, client: Uuid) -> GameDisk {
        let mut disks = self.disks(client).await;
        assert_eq!(disks.len(), 1, "{disks:?}");
        disks.remove(0)
    }

    async fn version_number(&self, version_id: Uuid) -> i64 {
        self.service
            .catalog
            .version(version_id)
            .await
            .unwrap()
            .unwrap()
            .number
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

    async fn published(&self, image: &str) -> Option<i64> {
        let image = self.service.catalog.image(image).await.unwrap().unwrap();
        Some(self.version_number(image.published_version_id?).await)
    }

    async fn sql_time(&self, modifier: &str) -> String {
        sqlx::query_scalar("SELECT strftime('%Y-%m-%dT%H:%M:%SZ', 'now', ?1)")
            .bind(modifier)
            .fetch_one(self.service.catalog.pool())
            .await
            .unwrap()
    }
}

/// A game base whose every block differs, tagged by `n`.
fn game_bytes(n: u8) -> Vec<u8> {
    (0..GAME_BYTES)
        .map(|i| ((i / 97) as u8).wrapping_add(n))
        .collect()
}

fn volume(disk: &GameDisk) -> VolumeName {
    VolumeName::parse(&disk.volume_name).unwrap()
}

fn sanboots(script: &str) -> bool {
    script.contains("sanboot --keep")
}

#[tokio::test]
async fn two_clients_keep_separate_game_writes() {
    let (rig, game) = Rig::with_images().await;
    let a = rig.system_disk_client(MAC_A, "persistent").await;
    let b = rig.system_disk_client(MAC_B, "persistent").await;
    for client in [a, b] {
        let reply = rig
            .assign_game(
                client,
                "steam",
                json!({ "lun": 1, "writeback": "disposable" }),
            )
            .await;
        assert_eq!(reply.status, StatusCode::OK, "{}", reply.text());
        assert_eq!(reply.json()["games"][0]["image_name"], "steam");
    }
    for mac in [MAC_A, MAC_B] {
        let script = rig.boot(mac).await;
        assert!(sanboots(&script), "{script}");
        assert!(
            script.contains("game steam v1 (disposable) on LUN 1"),
            "{script}"
        );
    }
    let (disk_a, disk_b) = (rig.disk(a).await, rig.disk(b).await);
    assert_ne!(disk_a.volume_name, disk_b.volume_name);
    let (ta, tb) = (rig.target(a).await, rig.target(b).await);
    assert_eq!(rig.fake.luns_of(&ta).get(&1), Some(&volume(&disk_a)));
    assert_eq!(rig.fake.luns_of(&tb).get(&1), Some(&volume(&disk_b)));
    assert_eq!(rig.fake.volume_bytes(&volume(&disk_a)).unwrap(), game);

    rig.fake.set_logged_in(&ta, true);
    rig.fake.set_logged_in(&tb, true);
    rig.fake
        .guest_write(&volume(&disk_a), 4096, b"A's save game")
        .unwrap();
    rig.fake
        .guest_write(&volume(&disk_b), 4096, b"B's settings")
        .unwrap();
    let on_a = rig.fake.volume_bytes(&volume(&disk_a)).unwrap();
    let on_b = rig.fake.volume_bytes(&volume(&disk_b)).unwrap();
    assert_eq!(&on_a[4096..4109], b"A's save game");
    assert_eq!(&on_b[4096..4108], b"B's settings");
    assert_eq!(on_b[4108..], game[4108..], "B sees none of A's write");
    let base = rig.version_volume("steam", 1).await;
    assert_eq!(
        rig.fake.volume_bytes(&base).unwrap(),
        game,
        "the base is unchanged"
    );
    assert!(
        rig.fake.guest_write(&base, 0, b"x").is_err(),
        "the base is not exported"
    );
}

#[tokio::test]
async fn running_clients_keep_their_game_version() {
    let (rig, _) = Rig::with_images().await;
    let a = rig.system_disk_client(MAC_A, "persistent").await;
    rig.assign_game(a, "steam", json!({ "lun": 2, "writeback": "disposable" }))
        .await;
    assert!(sanboots(&rig.boot(MAC_A).await));
    let first = rig.disk(a).await;
    let target = rig.target(a).await;
    rig.fake.set_logged_in(&target, true);

    // A new game version is published while the client runs.
    let v2 = game_bytes(2);
    rig.import("steam", &v2).await;
    assert_eq!(rig.publish("steam", 2).await["state"], "succeeded");
    assert_eq!(
        rig.disk(a).await.id,
        first.id,
        "the running client keeps its disk"
    );
    assert_eq!(rig.version_number(first.version_id).await, 1);
    let reply = rig
        .api(Method::POST, "/api/v1/images/steam/versions/1/retire", None)
        .await;
    assert_eq!(reply.status, StatusCode::CONFLICT);
    assert!(
        reply.text().contains("1 live game disk"),
        "{}",
        reply.text()
    );

    // A boot request while still logged in cannot swap the LUN: retry.
    let script = rig.boot(MAC_A).await;
    assert!(!sanboots(&script), "{script}");
    assert!(script.contains("sleep"), "{script}");
    assert_eq!(rig.fake.luns_of(&target).get(&2), Some(&volume(&first)));

    // After a verified logout the next boot gets version 2.
    rig.fake.set_logged_in(&target, false);
    let script = rig.boot(MAC_A).await;
    assert!(
        script.contains("game steam v2 (disposable) on LUN 2"),
        "{script}"
    );
    let second = rig.disk(a).await;
    assert_ne!(second.id, first.id);
    assert_eq!(rig.version_number(second.version_id).await, 2);
    assert_eq!(rig.fake.volume_bytes(&volume(&second)).unwrap(), v2);
    assert!(!rig.fake.volume_names().contains(&volume(&first)));
    let retired = rig
        .job(Method::POST, "/api/v1/images/steam/versions/1/retire", None)
        .await;
    assert_eq!(retired["state"], "succeeded", "{retired}");

    // A persistent game disk stays on its version until it is reset.
    let b = rig.system_disk_client(MAC_B, "persistent").await;
    rig.assign_game(b, "steam", json!({ "lun": 1, "writeback": "persistent" }))
        .await;
    rig.boot(MAC_B).await;
    let kept = rig.disk(b).await;
    rig.import("steam", &game_bytes(3)).await;
    rig.publish("steam", 3).await;
    rig.boot(MAC_B).await;
    assert_eq!(rig.disk(b).await.id, kept.id);
    assert_eq!(rig.version_number(kept.version_id).await, 2);

    let tb = rig.target(b).await;
    rig.fake.set_logged_in(&tb, true);
    let job = rig
        .job(
            Method::POST,
            &format!("/api/v1/clients/{b}/games/steam/reset"),
            None,
        )
        .await;
    assert_eq!(job["state"], "failed");
    assert_eq!(job["error_code"], "session_attached");
    assert_eq!(
        rig.disk(b).await.id,
        kept.id,
        "a refused reset keeps the disk"
    );
    rig.fake.set_logged_in(&tb, false);
    let job = rig
        .job(
            Method::POST,
            &format!("/api/v1/clients/{b}/games/steam/reset"),
            None,
        )
        .await;
    assert_eq!(job["state"], "succeeded", "{job}");
    assert!(rig.disks(b).await.is_empty());
    assert!(rig.fake.luns_of(&tb).is_empty(), "the LUN was unmapped");
    assert!(rig.boot(MAC_B).await.contains("game steam v3 (persistent)"));
    assert!(rig.service.orphans().await.unwrap().is_empty());
}

#[tokio::test]
async fn incremental_update_writes_only_what_changed() {
    let (rig, v1) = Rig::with_images().await;
    let mut v2 = v1.clone();
    v2[3 * BLOCK + 11] ^= 0x5a;
    let path = rig.file("steam-update.img", &v2);
    let job = rig
        .job(
            Method::POST,
            "/api/v1/images/steam/update",
            Some(json!({ "path": path, "note": "patch 1.0.1" })),
        )
        .await;
    assert_eq!(job["state"], "succeeded", "{job}");
    let r = &job["result"];
    assert_eq!(r["number"], 2);
    assert_eq!(r["parent_number"], 1);
    assert_eq!(r["written_bytes"], BLOCK);
    assert_eq!(r["compared_bytes"], GAME_BYTES);
    assert_eq!(r["blake3"], diskora_storage::blake3_hex(&v2));

    let base1 = rig.version_volume("steam", 1).await;
    let base2 = rig.version_volume("steam", 2).await;
    assert_eq!(
        rig.fake.volume_bytes(&base1).unwrap(),
        v1,
        "the parent is unchanged"
    );
    assert_eq!(rig.fake.volume_bytes(&base2).unwrap(), v2);
    let listed = rig.client().volume_list().await.unwrap();
    let info = listed.iter().find(|v| v.name == base2).unwrap();
    assert!(info.read_only, "the staged version is protected");
    assert_eq!(
        info.origin.as_deref(),
        Some(base1.as_str()),
        "a snapshot of v1"
    );
    let image = rig.service.catalog.image("steam").await.unwrap().unwrap();
    let staged = rig
        .service
        .catalog
        .version_by_number(image.id, 2)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(staged.state, VersionState::Validated);
    assert_eq!(staged.note.as_deref(), Some("patch 1.0.1"));
    assert_eq!(
        rig.published("steam").await,
        Some(1),
        "staged, not published"
    );

    // An update must keep the disk's size; the failed draft leaves nothing.
    let short = rig.file("steam-short.img", &v2[..GAME_BYTES - BLOCK]);
    let job = rig
        .job(
            Method::POST,
            "/api/v1/images/steam/update",
            Some(json!({ "path": short, "from_version": 2 })),
        )
        .await;
    assert_eq!(job["state"], "failed");
    assert_eq!(job["error_code"], "invalid_request");
    assert!(job["error_message"].as_str().unwrap().contains("size"));
    rig.fake
        .fail_next("volume_sync", diskora_storage::ErrorCode::Backend);
    let job = rig
        .job(
            Method::POST,
            "/api/v1/images/steam/update",
            Some(json!({ "path": path })),
        )
        .await;
    assert_eq!(job["state"], "failed");
    let v3 = rig
        .service
        .catalog
        .version_by_number(image.id, 3)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(v3.state, VersionState::Retired);
    assert!(rig.service.orphans().await.unwrap().is_empty());
    assert_eq!(rig.published("steam").await, Some(1));
}

#[tokio::test]
async fn scheduled_promotion_waits_until_due() {
    let (rig, _) = Rig::with_images().await;
    rig.import("steam", &game_bytes(2)).await;
    let at = rig.sql_time("+2 seconds").await;
    let job = rig
        .submit(
            Method::POST,
            "/api/v1/images/steam/publish",
            Some(json!({ "version": 2, "at": at })),
        )
        .await;
    assert_eq!(job["state"], "queued");
    assert!(job["not_before"].as_str().unwrap().starts_with(&at[..19]));
    tokio::time::sleep(std::time::Duration::from_millis(800)).await;
    let now = get(
        &rig.admin,
        &format!("/api/v1/jobs/{}", job["id"].as_str().unwrap()),
        Some(TOKEN),
    )
    .await
    .json();
    assert_eq!(now["state"], "queued", "not due yet");
    assert_eq!(rig.published("steam").await, Some(1));
    let done = rig.wait(job["id"].as_str().unwrap()).await;
    assert_eq!(done["state"], "succeeded", "{done}");
    assert_eq!(rig.published("steam").await, Some(2));

    // A scheduled promotion can be cancelled before it is due.
    rig.import("steam", &game_bytes(3)).await;
    let later = rig.sql_time("+1 day").await;
    let job = rig
        .submit(
            Method::POST,
            "/api/v1/images/steam/publish",
            Some(json!({ "version": 3, "at": later })),
        )
        .await;
    let cancelled = rig
        .api(
            Method::POST,
            &format!("/api/v1/jobs/{}/cancel", job["id"].as_str().unwrap()),
            None,
        )
        .await
        .json();
    assert_eq!(cancelled["state"], "cancelled");
    assert_eq!(rig.published("steam").await, Some(2));

    for bad in [
        rig.sql_time("-1 minute").await,
        rig.sql_time("+400 days").await,
        "next tuesday".to_owned(),
    ] {
        let reply = rig
            .api(
                Method::POST,
                "/api/v1/images/steam/publish",
                Some(json!({ "version": 3, "at": bad })),
            )
            .await;
        assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{bad}");
    }
}

#[tokio::test]
async fn rollback_returns_to_the_previous_version() {
    let (rig, _) = Rig::with_images().await;
    let reply = rig
        .api(Method::POST, "/api/v1/images/steam/rollback", None)
        .await;
    assert_eq!(reply.status, StatusCode::CONFLICT);
    assert_eq!(reply.json()["error"]["code"], "no_previous_version");

    rig.import("steam", &game_bytes(2)).await;
    rig.import("steam", &game_bytes(3)).await;
    rig.publish("steam", 2).await;
    let job = rig
        .job(Method::POST, "/api/v1/images/steam/rollback", None)
        .await;
    assert_eq!(job["state"], "succeeded", "{job}");
    assert_eq!(rig.published("steam").await, Some(1));
    let view = get(&rig.admin, "/api/v1/images/steam", Some(TOKEN))
        .await
        .json();
    let latest = &view["publications"][0];
    assert_eq!(latest["action"], "rollback");
    assert_eq!(view["publications"].as_array().unwrap().len(), 3);

    // Rolling back again undoes the rollback.
    rig.job(Method::POST, "/api/v1/images/steam/rollback", None)
        .await;
    assert_eq!(rig.published("steam").await, Some(2));
    // Only versions that were live before are rollback targets.
    let reply = rig
        .api(
            Method::POST,
            "/api/v1/images/steam/rollback",
            Some(json!({ "version": 3 })),
        )
        .await;
    assert_eq!(reply.status, StatusCode::CONFLICT);
    let job = rig
        .job(
            Method::POST,
            "/api/v1/images/steam/rollback",
            Some(json!({ "version": 1 })),
        )
        .await;
    assert_eq!(job["state"], "succeeded");
    assert_eq!(rig.published("steam").await, Some(1));
}

#[tokio::test]
async fn maintenance_game_disk_promotes_to_a_new_version() {
    let (rig, game) = Rig::with_images().await;
    let a = rig.system_disk_client(MAC_A, "persistent").await;
    rig.assign_game(a, "steam", json!({ "lun": 1, "writeback": "maintenance" }))
        .await;
    rig.boot(MAC_A).await;
    let disk = rig.disk(a).await;
    let target = rig.target(a).await;
    rig.fake.set_logged_in(&target, true);
    rig.fake
        .guest_write(&volume(&disk), 8192, b"updated by the launcher")
        .unwrap();

    let uri = format!("/api/v1/clients/{a}/games/steam/promote");
    let job = rig.job(Method::POST, &uri, None).await;
    assert_eq!(job["error_code"], "session_attached", "{job}");
    rig.fake.set_logged_in(&target, false);
    let job = rig
        .job(
            Method::POST,
            &uri,
            Some(json!({ "note": "launcher update" })),
        )
        .await;
    assert_eq!(job["state"], "succeeded", "{job}");
    assert_eq!(job["result"]["number"], 2);
    let v2 = rig.version_volume("steam", 2).await;
    let bytes = rig.fake.volume_bytes(&v2).unwrap();
    assert_eq!(&bytes[8192..8215], b"updated by the launcher");
    assert_eq!(
        rig.fake
            .volume_bytes(&rig.version_volume("steam", 1).await)
            .unwrap(),
        game
    );
    assert!(
        rig.disks(a).await.is_empty(),
        "the maintenance disk is gone"
    );
    assert!(!rig.fake.volume_names().contains(&volume(&disk)));
    assert!(rig.fake.luns_of(&target).is_empty());
    assert_eq!(rig.publish("steam", 2).await["state"], "succeeded");
}

#[tokio::test]
async fn game_assignment_rules() {
    let (rig, _) = Rig::with_images().await;
    rig.image("doom", "game", &game_bytes(9)).await;
    let a = rig.system_disk_client(MAC_A, "persistent").await;

    // A game image never boots as a system disk.
    let reply = rig
        .api(
            Method::PUT,
            &format!("/api/v1/clients/{a}/assignment"),
            Some(json!({ "profile": "system-disk", "image": "steam", "writeback": "persistent" })),
        )
        .await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{}", reply.text());
    // And a system image is not a game.
    let reply = rig
        .assign_game(a, "win11", json!({ "lun": 1, "writeback": "disposable" }))
        .await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{}", reply.text());
    for lun in [0, 8] {
        let reply = rig
            .assign_game(a, "steam", json!({ "lun": lun, "writeback": "disposable" }))
            .await;
        assert_eq!(reply.status, StatusCode::BAD_REQUEST, "LUN {lun}");
    }
    let ok = rig
        .assign_game(a, "steam", json!({ "lun": 1, "writeback": "disposable" }))
        .await;
    assert_eq!(ok.status, StatusCode::OK);
    let taken = rig
        .assign_game(a, "doom", json!({ "lun": 1, "writeback": "disposable" }))
        .await;
    assert_eq!(taken.status, StatusCode::CONFLICT);
    assert_eq!(taken.json()["error"]["code"], "lun_taken");
    let pinned = rig
        .assign_game(
            a,
            "doom",
            json!({ "lun": 2, "writeback": "persistent", "version": 1 }),
        )
        .await;
    assert_eq!(pinned.status, StatusCode::OK, "{}", pinned.text());
    assert_eq!(pinned.json()["games"][1]["version"], 1);
    let reply = rig
        .api(Method::POST, "/api/v1/images/doom/versions/1/retire", None)
        .await;
    assert_eq!(
        reply.status,
        StatusCode::CONFLICT,
        "pinned by a game assignment"
    );

    let stranger = rig
        .store
        .discover(MacAddress::parse("52:54:00:aa:10:09").unwrap())
        .await
        .unwrap();
    let reply = rig
        .assign_game(
            stranger.id,
            "steam",
            json!({ "lun": 1, "writeback": "disposable" }),
        )
        .await;
    assert_eq!(reply.status, StatusCode::CONFLICT);
    assert_eq!(reply.json()["error"]["code"], "client_not_enrolled");

    let path = rig.file("game.wim", b"not really a wim");
    let reply = rig
        .api(
            Method::POST,
            "/api/v1/images/import",
            Some(json!({ "image": "steam", "path": path, "format": "wim",
                          "wim_index": 1, "size_bytes": 2u64 << 30 })),
        )
        .await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{}", reply.text());

    // Both games boot; unassigning a disposable game removes its disk at the
    // next boot.
    let script = rig.boot(MAC_A).await;
    assert!(
        script.contains("on LUN 1") && script.contains("on LUN 2"),
        "{script}"
    );
    assert_eq!(rig.disks(a).await.len(), 2);
    let reply = rig
        .api(
            Method::DELETE,
            &format!("/api/v1/clients/{a}/games/steam"),
            None,
        )
        .await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply.json()["games"].as_array().unwrap().len(), 1);
    let script = rig.boot(MAC_A).await;
    assert!(!script.contains("on LUN 1"), "{script}");
    let target = rig.target(a).await;
    assert_eq!(
        rig.fake
            .luns_of(&target)
            .keys()
            .copied()
            .collect::<Vec<_>>(),
        [2]
    );
    assert_eq!(rig.disks(a).await.len(), 1);
    assert!(rig.service.orphans().await.unwrap().is_empty());
}

#[tokio::test]
async fn reset_and_reconcile_cover_game_disks() {
    let (rig, _) = Rig::with_images().await;
    let a = rig.system_disk_client(MAC_A, "persistent").await;
    rig.assign_game(a, "steam", json!({ "lun": 1, "writeback": "persistent" }))
        .await;
    rig.boot(MAC_A).await;
    let disk = rig.disk(a).await;
    let target = rig.target(a).await;

    // A client reset discards the game disk with the system session.
    rig.fake.set_logged_in(&target, true);
    let job = rig
        .job(Method::POST, &format!("/api/v1/clients/{a}/reset"), None)
        .await;
    assert_eq!(job["error_code"], "session_attached");
    assert_eq!(rig.disk(a).await.id, disk.id);
    rig.fake.set_logged_in(&target, false);
    let job = rig
        .job(Method::POST, &format!("/api/v1/clients/{a}/reset"), None)
        .await;
    assert_eq!(job["state"], "succeeded", "{job}");
    assert_eq!(job["result"]["game_disks"][0], disk.id.to_string());
    assert!(rig.disks(a).await.is_empty());
    assert!(!rig.fake.volume_names().contains(&volume(&disk)));

    // A game disk that vanished behind Diskora's back is flagged, skipped at
    // boot (the system disk still boots), and recovered by an operator.
    rig.boot(MAC_A).await;
    let disk = rig.disk(a).await;
    let target = rig.target(a).await;
    rig.client().target_remove(&target).await.unwrap();
    rig.client()
        .volume_remove(&disk.volume_ref().unwrap().unwrap())
        .await
        .unwrap();
    let report = rig
        .api(Method::POST, "/api/v1/storage/reconcile", None)
        .await
        .json();
    assert_eq!(
        report["game_disks_unknown"][0],
        disk.id.to_string(),
        "{report}"
    );
    let script = rig.boot(MAC_A).await;
    assert!(sanboots(&script), "{script}");
    assert!(script.contains("needs recovery"), "{script}");
    assert_eq!(rig.disk(a).await.state, SessionState::Unknown);
    let reply = rig
        .api(
            Method::POST,
            &format!("/api/v1/game-disks/{}/recover", disk.id),
            Some(json!({ "action": "forget" })),
        )
        .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.text());
    assert_eq!(reply.json()["state"], "removed");
    let script = rig.boot(MAC_A).await;
    assert!(
        script.contains("game steam v1 (persistent) on LUN 1"),
        "{script}"
    );
    assert!(rig.service.orphans().await.unwrap().is_empty());
}
