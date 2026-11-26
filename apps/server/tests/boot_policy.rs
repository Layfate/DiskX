mod common;

use std::sync::Arc;

use axum::http::StatusCode;
use axum::Router;
use common::{get, Lab, TOKEN};
use diskora_server::boot::{boot_router, BootError, BootService, DiagnosticPayload};
use diskora_server::config::{ArtifactConfig, DiagnosticProfileConfig};
use diskora_server::db::{ClientState, ClientStore, Profile};
use diskora_server::MacAddress;
use sha2::{Digest, Sha256};

const BASE: &str = "http://192.168.50.10:8080";
const KERNEL: &[u8] = b"fake kernel bytes";
const INITRD: &[u8] = b"fake initramfs bytes";

fn sha256(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn write_profile(lab: &Lab) -> DiagnosticProfileConfig {
    std::fs::write(lab.path("vmlinuz"), KERNEL).unwrap();
    std::fs::write(lab.path("initrd.img"), INITRD).unwrap();
    DiagnosticProfileConfig {
        kernel: ArtifactConfig {
            path: lab.path("vmlinuz"),
            sha256: sha256(KERNEL),
        },
        initrd: ArtifactConfig {
            path: lab.path("initrd.img"),
            sha256: sha256(INITRD),
        },
        cmdline: "console=tty0 console=ttyS0,115200n8".into(),
    }
}

async fn setup() -> (Lab, ClientStore, Arc<BootService>, Router) {
    let lab = Lab::new();
    let store = lab.store().await;
    let payload = DiagnosticPayload::load(&write_profile(&lab)).unwrap();
    let service = Arc::new(BootService::new(store.clone(), BASE, Some(payload)));
    let router = boot_router(service.clone());
    (lab, store, service, router)
}

fn mac(s: &str) -> MacAddress {
    s.parse().unwrap()
}

fn assert_exit_script(script: &str) {
    assert!(script.starts_with("#!ipxe\n"), "{script}");
    assert!(script.trim_end().ends_with("exit"), "{script}");
    assert!(!script.contains("kernel "), "{script}");
    assert!(!script.contains("boot\n"), "{script}");
}

#[tokio::test]
async fn malformed_macs_leave_catalog_unchanged() {
    let (_lab, store, _service, router) = setup().await;
    for bad in [
        "zz:zz:zz:zz:zz:zz.ipxe",
        "52:54:00:12:34.ipxe",
        "ff:ff:ff:ff:ff:ff.ipxe",
        "00:00:00:00:00:00.ipxe",
        "%2e%2e%2fetc.ipxe",
        ".ipxe",
    ] {
        let reply = get(&router, &format!("/boot/v1/clients/{bad}"), None).await;
        assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{bad}");
        assert_eq!(reply.headers["cache-control"], "no-store");
    }
    let reply = get(&router, "/boot/v1/clients/52:54:00:12:34:56", None).await;
    assert_eq!(reply.status, StatusCode::NOT_FOUND, "missing .ipxe suffix");
    assert_eq!(store.count().await.unwrap(), 0);
}

#[tokio::test]
async fn new_client_gets_exit_script_and_is_discovered_once() {
    let (_lab, store, _service, router) = setup().await;
    for spelling in [
        "52:54:00:12:34:56",
        "52:54:00:12:34:56",
        "52-54-00-12-34-56",
    ] {
        let reply = get(&router, &format!("/boot/v1/clients/{spelling}.ipxe"), None).await;
        assert_eq!(reply.status, StatusCode::OK);
        assert_eq!(reply.headers["cache-control"], "no-store");
        assert!(reply.headers["content-type"]
            .to_str()
            .unwrap()
            .starts_with("text/plain"));
        assert_exit_script(&reply.text());
    }
    let clients = store.list().await.unwrap();
    assert_eq!(clients.len(), 1);
    assert_eq!(clients[0].state, ClientState::Discovered);
}

#[tokio::test]
async fn enrolled_but_unassigned_client_gets_exit_script() {
    let (_lab, store, service, _router) = setup().await;
    let m = mac("52:54:00:12:34:57");
    let id = store.discover(m).await.unwrap().id;
    store.enroll(id).await.unwrap();
    assert_exit_script(&service.script_for(m).await.unwrap());
}

#[tokio::test]
async fn enrolled_assigned_client_gets_diagnostic_script() {
    let (_lab, store, service, router) = setup().await;
    let m = mac("52:54:00:12:34:58");
    let id = store.discover(m).await.unwrap().id;
    store.enroll(id).await.unwrap();
    store.assign(id, Profile::LinuxDiagnostic).await.unwrap();

    let script = service.script_for(m).await.unwrap();
    assert!(script.starts_with("#!ipxe\n"));
    assert!(script.contains(&format!(
        "kernel {BASE}/boot/v1/artifacts/linux-diagnostic/kernel initrd=initrd console=tty0 console=ttyS0,115200n8\n"
    )));
    assert!(script.contains(&format!(
        "initrd --name initrd {BASE}/boot/v1/artifacts/linux-diagnostic/initrd\n"
    )));
    assert!(script.contains(&sha256(KERNEL)));
    assert!(script.contains(&sha256(INITRD)));
    assert!(script.trim_end().ends_with("boot"));

    // The artifacts named in the script serve the verified bytes.
    let kernel = get(&router, "/boot/v1/artifacts/linux-diagnostic/kernel", None).await;
    assert_eq!(kernel.status, StatusCode::OK);
    assert_eq!(kernel.body, KERNEL);
    assert_eq!(kernel.headers["cache-control"], "no-store");
    let initrd = get(&router, "/boot/v1/artifacts/linux-diagnostic/initrd", None).await;
    assert_eq!(initrd.body, INITRD);
    let other = get(
        &router,
        "/boot/v1/artifacts/linux-diagnostic/../../catalog.db",
        None,
    )
    .await;
    assert_eq!(other.status, StatusCode::NOT_FOUND);

    // A different, unassigned client still gets an exit script.
    assert_exit_script(&service.script_for(mac("52:54:00:12:34:59")).await.unwrap());
}

#[tokio::test]
async fn boot_listener_has_no_admin_routes() {
    let (_lab, _store, _service, router) = setup().await;
    for uri in [
        "/healthz",
        "/api/v1/health",
        "/api/v1/clients",
        "/api/v1/clients/00000000-0000-4000-8000-000000000000/enroll",
    ] {
        let reply = get(&router, uri, Some(TOKEN)).await;
        assert_eq!(reply.status, StatusCode::NOT_FOUND, "{uri}");
    }
}

#[tokio::test]
async fn entry_script_chains_by_mac() {
    let (_lab, _store, _service, router) = setup().await;
    let reply = get(&router, "/boot/v1/entry.ipxe", None).await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply.headers["cache-control"], "no-store");
    assert!(reply.text().contains(&format!(
        "chain --autofree {BASE}/boot/v1/clients/${{netX/mac}}.ipxe"
    )));
}

#[test]
fn checksum_mismatch_refuses_payload() {
    let lab = Lab::new();
    let mut profile = write_profile(&lab);
    profile.initrd.sha256 = sha256(b"something else");
    let err = DiagnosticPayload::load(&profile).unwrap_err();
    assert!(
        matches!(err, BootError::ChecksumMismatch { name: "initrd", .. }),
        "{err}"
    );
}
