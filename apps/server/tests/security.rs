//! v0.7.0 hardening: TLS listeners and certificate reload, remote admin
//! only with TLS, failed-authentication lockout, boot request limits, the
//! discovery cap, and the Secure Boot (shim and GRUB) script path.

mod common;

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{Method, Request, StatusCode};
use axum::Router;
use common::{admin, get, Lab, TOKEN};
use diskora_server::boot::{boot_router, BootService, DiagnosticPayload};
use diskora_server::config::{ArtifactConfig, DiagnosticProfileConfig};
use diskora_server::server::BoundServer;
use diskora_server::tls::{self_signed, ReloadingResolver};
use diskora_server::{MacAddress, ServerConfig};
use http_body_util::BodyExt;
use sha2::{Digest, Sha256};
use tower::ServiceExt;

const BASE: &str = "http://192.168.50.10:8080";

fn write_pair(dir: &Path, name: &str) -> (PathBuf, PathBuf, String) {
    let (cert, key) = self_signed(&["127.0.0.1".into()], 30).unwrap();
    let cert_path = dir.join(format!("{name}.crt"));
    let key_path = dir.join(format!("{name}.key"));
    std::fs::write(&cert_path, &cert).unwrap();
    std::fs::write(&key_path, key).unwrap();
    common::restrict(&key_path);
    (cert_path, key_path, cert)
}

fn client_trusting(cert_pem: &str) -> reqwest::Client {
    reqwest::Client::builder()
        .no_proxy()
        .tls_built_in_root_certs(false)
        .add_root_certificate(reqwest::Certificate::from_pem(cert_pem.as_bytes()).unwrap())
        .build()
        .unwrap()
}

#[tokio::test]
async fn admin_listener_serves_https_with_its_certificate_only() {
    let lab = Lab::new();
    let token = lab.write_token();
    let (cert, key, cert_pem) = write_pair(lab.dir.path(), "admin");
    let config = ServerConfig::from_toml(&format!(
        r#"
[admin]
listen = "127.0.0.1:0"
token_file = {token:?}
tls = {{ cert_file = {cert:?}, key_file = {key:?} }}
[catalog]
path = {catalog:?}
"#,
        catalog = lab.catalog(),
    ))
    .unwrap();
    let server = BoundServer::bind(&config).await.unwrap();
    let addr = server.admin_addr();
    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    let task = tokio::spawn(server.serve(async {
        let _ = rx.await;
    }));

    let https = client_trusting(&cert_pem);
    let reply = https
        .get(format!("https://{addr}/api/v1/whoami"))
        .bearer_auth(TOKEN)
        .send()
        .await
        .unwrap();
    assert_eq!(reply.status(), 200);
    assert_eq!(
        reply.json::<serde_json::Value>().await.unwrap()["role"],
        "admin"
    );

    // Plain HTTP to the TLS port gets nowhere.
    let plain = reqwest::Client::builder().no_proxy().build().unwrap();
    assert!(plain
        .get(format!("http://{addr}/healthz"))
        .send()
        .await
        .map(|r| r.status().is_success())
        .unwrap_or(false)
        .eq(&false));
    // A client that does not trust this certificate refuses it.
    let (_, _, other_pem) = write_pair(lab.dir.path(), "other");
    assert!(client_trusting(&other_pem)
        .get(format!("https://{addr}/healthz"))
        .send()
        .await
        .is_err());

    tx.send(()).unwrap();
    task.await.unwrap().unwrap();
}

#[test]
fn remote_admin_needs_tls() {
    let base = |extra: &str| {
        format!(
            "[admin]\nlisten = \"192.0.2.10:7480\"\n{extra}\n[catalog]\npath = \"/var/lib/diskora/catalog.db\"\n"
        )
    };
    let err = ServerConfig::from_toml(&base(""))
        .unwrap()
        .validate()
        .unwrap_err();
    assert!(err.to_string().contains("[admin.tls]"), "{err}");
    ServerConfig::from_toml(&base(
        "tls = { cert_file = \"/etc/diskora/tls/admin.crt\", key_file = \"/etc/diskora/tls/admin.key\" }",
    ))
    .unwrap()
    .validate()
    .unwrap();
}

#[test]
fn agents_need_tls_or_an_explicit_plaintext_opt_in() {
    let with = |agents: &str| {
        ServerConfig::from_toml(&format!(
            "[catalog]\npath = \"/var/lib/diskora/catalog.db\"\n[agents]\nlisten = \"192.0.2.10:7481\"\n{agents}\n"
        ))
        .unwrap()
        .validate()
    };
    assert!(with("").is_err());
    assert!(with("allow_plaintext = true").is_ok());
    assert!(with("tls = { cert_file = \"/a.crt\", key_file = \"/a.key\" }").is_ok());
}

#[test]
fn certificates_reload_when_replaced_and_a_bad_replacement_is_ignored() {
    let dir = tempfile::tempdir().unwrap();
    let (cert, key, _) = write_pair(dir.path(), "live");
    let resolver = ReloadingResolver::new(&cert, &key).unwrap();
    let first = resolver.current().cert[0].clone();
    assert!(!resolver.refresh(), "nothing changed");

    // A renewed pair is picked up.
    std::thread::sleep(std::time::Duration::from_millis(20));
    let (new_cert, new_key) = self_signed(&["127.0.0.1".into()], 30).unwrap();
    std::fs::write(&cert, new_cert).unwrap();
    std::fs::write(&key, new_key).unwrap();
    assert!(resolver.refresh());
    let second = resolver.current().cert[0].clone();
    assert_ne!(first, second);

    // A broken file keeps the previous pair serving.
    std::thread::sleep(std::time::Duration::from_millis(20));
    std::fs::write(&cert, "not a certificate").unwrap();
    assert!(!resolver.refresh());
    assert_eq!(resolver.current().cert[0], second);
}

async fn from(
    router: &Router,
    ip: &str,
    method: Method,
    uri: &str,
    token: Option<&str>,
) -> StatusCode {
    let peer: SocketAddr = format!("{ip}:40000").parse().unwrap();
    let mut builder = Request::builder()
        .method(method)
        .uri(uri)
        .extension(ConnectInfo(peer));
    if let Some(t) = token {
        builder = builder.header("authorization", format!("Bearer {t}"));
    }
    router
        .clone()
        .oneshot(builder.body(Body::empty()).unwrap())
        .await
        .unwrap()
        .status()
}

#[tokio::test]
async fn repeated_failed_authentication_locks_out_that_address_only() {
    let lab = Lab::new();
    let router = admin(lab.store().await);
    for _ in 0..10 {
        let status = from(
            &router,
            "192.0.2.66",
            Method::GET,
            "/api/v1/clients",
            Some("wrong-token-xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx"),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }
    // The eleventh is refused before the token is looked at, even a valid one.
    assert_eq!(
        from(
            &router,
            "192.0.2.66",
            Method::GET,
            "/api/v1/clients",
            Some("wrong-token-xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx")
        )
        .await,
        StatusCode::TOO_MANY_REQUESTS
    );
    assert_eq!(
        from(
            &router,
            "192.0.2.66",
            Method::GET,
            "/api/v1/clients",
            Some(TOKEN)
        )
        .await,
        StatusCode::TOO_MANY_REQUESTS
    );
    // Another address is unaffected; successful requests never count.
    for _ in 0..30 {
        assert_eq!(
            from(
                &router,
                "192.0.2.67",
                Method::GET,
                "/api/v1/clients",
                Some(TOKEN)
            )
            .await,
            StatusCode::OK
        );
    }
}

fn sha256(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn payload(lab: &Lab) -> DiagnosticPayload {
    std::fs::write(lab.path("vmlinuz"), b"kernel").unwrap();
    std::fs::write(lab.path("initrd"), b"initrd").unwrap();
    DiagnosticPayload::load(&DiagnosticProfileConfig {
        kernel: ArtifactConfig {
            path: lab.path("vmlinuz"),
            sha256: sha256(b"kernel"),
        },
        initrd: ArtifactConfig {
            path: lab.path("initrd"),
            sha256: sha256(b"initrd"),
        },
        cmdline: "console=ttyS0,115200n8".into(),
    })
    .unwrap()
}

#[tokio::test]
async fn boot_requests_are_rate_limited_per_address() {
    let lab = Lab::new();
    let store = lab.store().await;
    let router =
        diskora_server::boot::limited(boot_router(Arc::new(BootService::new(store, BASE, None))));
    let mut limited = 0;
    for i in 0..60 {
        let status = from(
            &router,
            "192.168.50.77",
            Method::GET,
            &format!("/boot/v1/clients/52:54:00:00:01:{:02x}.ipxe", i % 4),
            None,
        )
        .await;
        if status == StatusCode::TOO_MANY_REQUESTS {
            limited += 1;
        }
    }
    // Burst 40 at 20/s: well over a dozen of 60 back-to-back requests are
    // refused, however fast the catalog answers.
    assert!(limited >= 10, "only {limited} of 60 were limited");
    assert_eq!(
        from(
            &router,
            "192.168.50.78",
            Method::GET,
            "/boot/v1/clients/52:54:00:00:02:01.ipxe",
            None
        )
        .await,
        StatusCode::OK
    );
}

#[tokio::test]
async fn discovery_stops_recording_new_clients_at_the_cap() {
    let lab = Lab::new();
    let store = lab.store().await;
    let service = Arc::new(BootService::new(store.clone(), BASE, None).with_discovery_cap(2));
    let router = boot_router(service);
    for m in ["52:54:00:00:03:01", "52:54:00:00:03:02"] {
        let reply = get(&router, &format!("/boot/v1/clients/{m}.ipxe"), None).await;
        assert_eq!(reply.status, StatusCode::OK);
    }
    let refused = get(&router, "/boot/v1/clients/52:54:00:00:03:03.ipxe", None).await;
    assert_eq!(refused.status, StatusCode::OK);
    assert!(
        refused.text().contains("not recorded"),
        "{}",
        refused.text()
    );
    assert_eq!(store.count().await.unwrap(), 2);
    // Known clients are still served and refreshed.
    let known = get(&router, "/boot/v1/clients/52:54:00:00:03:01.ipxe", None).await;
    assert!(known.text().contains("has no boot assignment"));
    // Enrolling one frees a place.
    let first = store.list().await.unwrap()[0].id;
    store.enroll(first).await.unwrap();
    get(&router, "/boot/v1/clients/52:54:00:00:03:03.ipxe", None).await;
    assert_eq!(store.count().await.unwrap(), 3);
}

#[tokio::test]
async fn grub_path_boots_only_the_diagnostic_profile() {
    let lab = Lab::new();
    let store = lab.store().await;
    let service = Arc::new(BootService::new(store.clone(), BASE, Some(payload(&lab))));
    let router = boot_router(service);

    let mac = "52:54:00:00:04:01";
    let unknown = get(&router, &format!("/boot/v1/clients/{mac}.grub"), None).await;
    assert_eq!(unknown.status, StatusCode::OK);
    assert!(unknown.text().contains("has no boot assignment"));
    assert!(unknown.text().trim_end().ends_with("exit"));
    assert!(!unknown.text().contains("linux "));

    let id = store.list().await.unwrap()[0].id;
    store.enroll(id).await.unwrap();
    store
        .assign(id, diskora_server::db::Profile::LinuxDiagnostic)
        .await
        .unwrap();
    let script = get(&router, &format!("/boot/v1/clients/{mac}.grub"), None)
        .await
        .text();
    assert!(script.contains("linux (http,192.168.50.10:8080)/boot/v1/artifacts/linux-diagnostic/kernel console=ttyS0,115200n8"), "{script}");
    assert!(
        script
            .contains("initrd (http,192.168.50.10:8080)/boot/v1/artifacts/linux-diagnostic/initrd"),
        "{script}"
    );
    assert!(script.trim_end().ends_with("boot"));
    assert!(script.contains(&sha256(b"kernel")));

    // Malformed MACs never reach the catalog.
    let bad = get(&router, "/boot/v1/clients/zz:54:00:00:04:01.grub", None).await;
    assert_eq!(bad.status, StatusCode::BAD_REQUEST);
    assert_eq!(store.count().await.unwrap(), 1);

    let parsed: MacAddress = mac.parse().unwrap();
    assert_eq!(parsed.to_string(), mac);
}

#[test]
fn grub_cfg_hands_over_to_the_boot_listener() {
    let config = ServerConfig::from_toml(
        r#"
[catalog]
path = "/var/lib/diskora/catalog.db"
[boot]
mode = "proxy"
interface = "enp3s0"
subnet = "192.168.50.0/24"
boot_address = "192.168.50.10"
[profiles.linux-diagnostic]
kernel = { path = "/k", sha256 = "0000000000000000000000000000000000000000000000000000000000000000" }
initrd = { path = "/i", sha256 = "0000000000000000000000000000000000000000000000000000000000000000" }
"#,
    )
    .unwrap();
    let boot = config.enabled_boot().unwrap().unwrap();
    let cfg = diskora_server::boot::grub_cfg(&boot);
    assert!(cfg.contains("insmod http"));
    assert!(
        cfg.contains("source (http,192.168.50.10:8080)/boot/v1/clients/${net_default_mac}.grub")
    );
}

#[tokio::test]
async fn agent_listener_over_tls() {
    let lab = Lab::new();
    let token = lab.write_token();
    let (cert, key, cert_pem) = write_pair(lab.dir.path(), "agents");
    // agents.listen needs a real port; borrow a free one.
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let config = ServerConfig::from_toml(&format!(
        r#"
[admin]
listen = "127.0.0.1:0"
token_file = {token:?}
[catalog]
path = {catalog:?}
[agents]
listen = "127.0.0.1:{port}"
tls = {{ cert_file = {cert:?}, key_file = {key:?} }}
"#,
        catalog = lab.catalog(),
    ))
    .unwrap();
    let server = BoundServer::bind(&config).await.unwrap();
    let agents = server.agents_addr().unwrap();
    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    let task = tokio::spawn(server.serve(async {
        let _ = rx.await;
    }));
    let reply = client_trusting(&cert_pem)
        .post(format!("https://{agents}/agent/v1/heartbeat"))
        .bearer_auth("dska_0000000000000000000000000000000000000000000000000000000000000000")
        .json(&serde_json::json!({}))
        .send()
        .await
        .unwrap();
    // TLS works; the made-up token does not.
    assert_eq!(reply.status(), 401);
    let body = reply.bytes().await.unwrap();
    assert!(String::from_utf8_lossy(&body).contains("unauthorized"));
    tx.send(()).unwrap();
    task.await.unwrap().unwrap();
    let _ = BodyExt::collect(Body::empty()).await;
}

/// GRUB's HTTP client matches `Content-Length:` case-sensitively, so the
/// boot listener must send title-case header names.
#[tokio::test]
async fn boot_listener_sends_title_case_headers() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let lab = Lab::new();
    let token = lab.write_token();
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let pl = payload(&lab);
    let config = ServerConfig::from_toml(&format!(
        r#"
[admin]
listen = "127.0.0.1:0"
token_file = {token:?}
[catalog]
path = {catalog:?}
[boot]
mode = "proxy"
interface = "lo"
subnet = "127.0.0.0/8"
boot_address = "127.0.0.1"
http_port = {port}
[profiles.linux-diagnostic]
kernel = {{ path = {k:?}, sha256 = "{ks}" }}
initrd = {{ path = {i:?}, sha256 = "{is}" }}
"#,
        catalog = lab.catalog(),
        k = lab.path("vmlinuz"),
        i = lab.path("initrd"),
        ks = sha256(b"kernel"),
        is = sha256(b"initrd"),
    ))
    .unwrap();
    drop(pl);
    let server = BoundServer::bind(&config).await.unwrap();
    let boot = server.boot_addr().unwrap();
    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    let task = tokio::spawn(server.serve(async {
        let _ = rx.await;
    }));
    let mut stream = tokio::net::TcpStream::connect(boot).await.unwrap();
    stream
        .write_all(b"GET /boot/v1/clients/52:54:00:00:05:01.grub HTTP/1.1\r\nHost: x\r\nUser-Agent: GRUB 2.12\r\n\r\n")
        .await
        .unwrap();
    let mut buf = vec![0u8; 4096];
    let n = tokio::time::timeout(std::time::Duration::from_secs(5), stream.read(&mut buf))
        .await
        .unwrap()
        .unwrap();
    let head = String::from_utf8_lossy(&buf[..n]);
    assert!(head.contains("\r\nContent-Length: "), "{head}");
    assert!(head.contains("\r\nCache-Control: no-store"), "{head}");
    tx.send(()).unwrap();
    task.await.unwrap().unwrap();
}
