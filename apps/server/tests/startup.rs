mod common;

use std::time::Duration;

use axum::http::StatusCode;
use common::{admin, get, Lab};
use diskora_server::config::{BootMode, ConfigError};
use diskora_server::server::BoundServer;
use diskora_server::ServerConfig;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const SHA: &str = "0000000000000000000000000000000000000000000000000000000000000000";

/// A valid proxy-mode configuration; each case below breaks one rule.
fn proxy(extra_boot: &str) -> String {
    format!(
        r#"
[catalog]
path = "catalog.db"

[boot]
mode = "proxy"
interface = "enp3s0"
subnet = "192.168.50.0/24"
boot_address = "192.168.50.10"
gateway = "192.168.50.1"
{extra_boot}

[profiles.linux-diagnostic]
kernel = {{ path = "vmlinuz", sha256 = "{SHA}" }}
initrd = {{ path = "initrd", sha256 = "{SHA}" }}
"#
    )
}

fn dedicated(extra_boot: &str) -> String {
    proxy(extra_boot).replace(r#"mode = "proxy""#, r#"mode = "dedicated""#)
}

fn check(toml: &str) -> Result<(), ConfigError> {
    ServerConfig::from_toml(toml)?.validate()
}

#[test]
fn config_check_accepts_valid_network() {
    check(&proxy("")).unwrap();
    check(&dedicated(
        "allow_dedicated_dhcp = true\nlease_range = { start = \"192.168.50.100\", end = \"192.168.50.200\" }",
    ))
    .unwrap();
}

#[test]
fn boot_is_disabled_by_default() {
    let config = ServerConfig::from_toml("[catalog]\npath = \"c.db\"\n").unwrap();
    config.validate().unwrap();
    assert_eq!(config.boot.mode, BootMode::Disabled);
    assert!(config.enabled_boot().unwrap().is_none());
}

/// (description, configuration, expected error)
type Case = (&'static str, String, fn(&ConfigError) -> bool);

#[test]
fn config_check_rejects_invalid_network() {
    let cases: Vec<Case> = vec![
        (
            "blank interface",
            proxy("").replace(r#"interface = "enp3s0""#, r#"interface = "   ""#),
            |e| matches!(e, ConfigError::BlankInterface(_)),
        ),
        (
            "missing interface",
            proxy("").replace("interface = \"enp3s0\"\n", ""),
            |e| matches!(e, ConfigError::BlankInterface(_)),
        ),
        (
            "out-of-subnet boot address",
            proxy("").replace("192.168.50.10", "192.168.51.10"),
            |e| matches!(e, ConfigError::BootAddressOutsideSubnet { .. }),
        ),
        (
            "boot address is the broadcast address",
            proxy("").replace("192.168.50.10", "192.168.50.255"),
            |e| matches!(e, ConfigError::BootAddressReserved(_)),
        ),
        (
            "dedicated DHCP without explicit opt-in",
            dedicated(
                "lease_range = { start = \"192.168.50.100\", end = \"192.168.50.200\" }",
            ),
            |e| matches!(e, ConfigError::DedicatedDhcpNotAllowed),
        ),
        (
            "dedicated DHCP with opt-in set to false",
            dedicated(
                "allow_dedicated_dhcp = false\nlease_range = { start = \"192.168.50.100\", end = \"192.168.50.200\" }",
            ),
            |e| matches!(e, ConfigError::DedicatedDhcpNotAllowed),
        ),
        (
            "dedicated DHCP without a lease range",
            dedicated("allow_dedicated_dhcp = true"),
            |e| matches!(e, ConfigError::MissingLeaseRange),
        ),
        (
            "out-of-subnet lease range",
            dedicated(
                "allow_dedicated_dhcp = true\nlease_range = { start = \"192.168.50.100\", end = \"192.168.51.20\" }",
            ),
            |e| matches!(e, ConfigError::LeaseRangeOutsideSubnet { .. }),
        ),
        (
            "reversed lease range",
            dedicated(
                "allow_dedicated_dhcp = true\nlease_range = { start = \"192.168.50.200\", end = \"192.168.50.100\" }",
            ),
            |e| matches!(e, ConfigError::LeaseRangeOrder { .. }),
        ),
        (
            "lease range covering the boot address",
            dedicated(
                "allow_dedicated_dhcp = true\nlease_range = { start = \"192.168.50.5\", end = \"192.168.50.50\" }",
            ),
            |e| matches!(e, ConfigError::LeaseRangeIncludesBootAddress(_)),
        ),
        (
            "lease range covering the gateway",
            dedicated(
                "allow_dedicated_dhcp = true\nlease_range = { start = \"192.168.50.1\", end = \"192.168.50.9\" }",
            ),
            |e| matches!(e, ConfigError::LeaseRangeIncludesGateway(_)),
        ),
        (
            "proxy mode with a configured lease range",
            proxy("lease_range = { start = \"192.168.50.100\", end = \"192.168.50.200\" }"),
            |e| matches!(e, ConfigError::LeaseRangeNotAllowed("proxy")),
        ),
        (
            "disabled mode with a configured lease range",
            "[catalog]\npath = \"c.db\"\n[boot]\nlease_range = { start = \"10.0.0.2\", end = \"10.0.0.9\" }\n"
                .to_owned(),
            |e| matches!(e, ConfigError::LeaseRangeNotAllowed("disabled")),
        ),
        (
            "subnet with host bits",
            proxy("").replace("192.168.50.0/24", "192.168.50.7/24"),
            |e| matches!(e, ConfigError::SubnetNotCanonical { .. }),
        ),
        (
            "non-loopback admin listener",
            format!("[admin]\nlisten = \"0.0.0.0:7480\"\n{}", proxy("")),
            |e| matches!(e, ConfigError::AdminNotLoopback(_)),
        ),
        (
            "enabled boot without a diagnostic profile",
            proxy("").split("[profiles.linux-diagnostic]").next().unwrap().to_owned(),
            |e| matches!(e, ConfigError::MissingDiagnosticProfile(_)),
        ),
        (
            "malformed artifact checksum",
            proxy("").replacen(SHA, "abc", 1),
            |e| matches!(e, ConfigError::InvalidSha256("kernel")),
        ),
    ];

    for (name, toml, expected) in cases {
        match check(&toml) {
            Ok(()) => panic!("{name}: accepted an invalid configuration"),
            Err(err) => assert!(expected(&err), "{name}: wrong error {err:?}"),
        }
    }
}

#[test]
fn config_rejects_unknown_keys() {
    let err = check(&proxy("allow_dhcp = true")).unwrap_err();
    assert!(matches!(err, ConfigError::Parse(_)), "{err:?}");
}

#[tokio::test]
async fn healthz_is_minimal() {
    let lab = Lab::new();
    let router = admin(lab.store().await);
    let reply = get(&router, "/healthz", None).await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply.text(), r#"{"status":"ok"}"#);
}

#[tokio::test]
async fn server_validates_before_listening() {
    let lab = Lab::new();
    let token = lab.write_token();
    let toml = format!(
        "[admin]\nlisten = \"127.0.0.1:0\"\ntoken_file = {token:?}\n{}",
        proxy("").replace(r#"interface = "enp3s0""#, r#"interface = """#)
    );
    let config = ServerConfig::from_toml(&toml).unwrap();
    let err = BoundServer::bind(&config).await.err().expect("must fail");
    assert!(err.to_string().contains("invalid configuration"), "{err}");
    assert!(!lab.catalog().exists(), "catalog created before validation");
}

#[tokio::test]
async fn server_serves_loopback_liveness_and_shuts_down() {
    let lab = Lab::new();
    let token = lab.write_token();
    let toml = format!(
        "[admin]\nlisten = \"127.0.0.1:0\"\ntoken_file = {token:?}\n[catalog]\npath = {:?}\n",
        lab.catalog()
    );
    let config = ServerConfig::from_toml(&toml).unwrap();
    let server = BoundServer::bind(&config).await.unwrap();
    let addr = server.admin_addr();
    assert!(addr.ip().is_loopback());
    assert!(
        server.boot_addr().is_none(),
        "boot listener started while disabled"
    );

    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
    let task = tokio::spawn(server.serve(async {
        let _ = stop_rx.await;
    }));

    let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
    stream
        .write_all(b"GET /healthz HTTP/1.1\r\nhost: localhost\r\nconnection: close\r\n\r\n")
        .await
        .unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).await.unwrap();
    assert!(response.starts_with("HTTP/1.1 200"), "{response}");
    assert!(response.ends_with(r#"{"status":"ok"}"#), "{response}");

    stop_tx.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("server did not shut down")
        .unwrap()
        .unwrap();
}

#[test]
fn example_config_validates_with_storage_enabled() {
    let example = include_str!("../../../config/diskora.example.toml");
    let config = ServerConfig::from_toml(example).unwrap();
    config.validate().unwrap();
    assert!(config.storage.is_none(), "storage is off by default");

    // Uncomment the [storage] block as an operator would.
    let enabled: String = example
        .lines()
        .map(|l| {
            let uncommented = l.strip_prefix("# ").unwrap_or(l);
            if uncommented.starts_with("[storage")
                || [
                    "boot_window_seconds",
                    "retry_seconds",
                    "helper_socket",
                    "portal",
                    "initiator_prefix",
                    "max_",
                    "snapshot_retention",
                    "job_workers",
                ]
                .iter()
                .any(|k| uncommented.starts_with(k))
            {
                uncommented.to_owned()
            } else {
                l.to_owned()
            }
        })
        .collect::<Vec<_>>()
        .join("\n");
    let config = ServerConfig::from_toml(&enabled).unwrap();
    config.validate().unwrap();
    let storage = config.storage.unwrap();
    assert_eq!(storage.portal.to_string(), "192.168.80.1:3260");
    assert_eq!(storage.snapshot_retention, 7);
    assert_eq!(storage.bootstorm.max_booting, 16);
    assert_eq!(storage.bootstorm.max_provisioning, 4);

    for (from, to) in [
        ("192.168.80.1:3260", "0.0.0.0:3260"),
        ("max_data_percent = 85", "max_data_percent = 0"),
        ("snapshot_retention = 7", "snapshot_retention = 0"),
        ("job_workers = 2", "job_workers = 99"),
        ("boot_window_seconds = 120", "boot_window_seconds = 1"),
        ("max_provisioning = 4", "max_provisioning = 0"),
        ("retry_seconds = 10", "retry_seconds = 1"),
        ("\"/run/diskora/helper.sock\"", "\"run/helper.sock\""),
        ("iqn.2026-11.invalid.diskora\"", "iqn.bad\""),
    ] {
        assert!(enabled.contains(from), "{from}");
        let bad = enabled.replace(from, to);
        let rejected = ServerConfig::from_toml(&bad).and_then(|c| c.validate());
        assert!(rejected.is_err(), "{to} was accepted");
    }
}

const STORAGE: &str = "\n[storage]\nportal = \"192.168.50.10:3260\"\ninitiator_prefix = \"iqn.2026-11.invalid.diskora\"\n";

#[test]
fn storage_alone_is_something_to_boot() {
    let without_diag = proxy("")
        .split("[profiles.linux-diagnostic]")
        .next()
        .unwrap()
        .to_owned();
    assert!(matches!(
        check(&without_diag),
        Err(ConfigError::MissingDiagnosticProfile(_))
    ));
    check(&format!("{without_diag}{STORAGE}")).unwrap();
}

#[tokio::test]
async fn storage_only_server_binds_its_boot_listener() {
    let lab = Lab::new();
    let token = lab.write_token();
    let toml = format!(
        "[admin]\nlisten = \"127.0.0.1:0\"\ntoken_file = {token:?}\n\n[catalog]\npath = {catalog:?}\n\n\
         [boot]\nmode = \"proxy\"\ninterface = \"lo\"\nsubnet = \"127.0.0.0/8\"\nboot_address = \"127.0.0.1\"\n\
         http_port = {port}\n{STORAGE}",
        catalog = lab.catalog(),
        port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port(),
    );
    let config = ServerConfig::from_toml(&toml).unwrap();
    config.validate().unwrap();
    let fake = std::sync::Arc::new(diskora_storage::fake::FakeStorage::new());
    let server = BoundServer::bind_with_storage(&config, Some(fake))
        .await
        .unwrap();
    let boot = server.boot_addr().expect("boot listener with storage only");
    let admin_addr = server.admin_addr();
    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    let task = tokio::spawn(server.serve(async {
        let _ = rx.await;
    }));

    let mut stream = tokio::net::TcpStream::connect(boot).await.unwrap();
    stream
        .write_all(b"GET /boot/v1/clients/52:54:00:00:00:09.ipxe HTTP/1.1\r\nhost: x\r\nconnection: close\r\n\r\n")
        .await
        .unwrap();
    let mut reply = String::new();
    stream.read_to_string(&mut reply).await.unwrap();
    assert!(reply.starts_with("HTTP/1.1 200"), "{reply}");
    assert!(reply.trim_end().ends_with("exit"), "{reply}");

    let mut stream = tokio::net::TcpStream::connect(admin_addr).await.unwrap();
    stream
        .write_all(format!("GET /api/v1/health HTTP/1.1\r\nhost: x\r\nauthorization: Bearer {}\r\nconnection: close\r\n\r\n", common::TOKEN).as_bytes())
        .await
        .unwrap();
    let mut reply = String::new();
    stream.read_to_string(&mut reply).await.unwrap();
    assert!(reply.starts_with("HTTP/1.1 200"), "{reply}");
    assert!(reply.contains(r#""storage":"ok""#), "{reply}");

    tx.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(15), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}
