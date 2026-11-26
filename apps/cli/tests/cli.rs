//! Drives the real `diskora` binary against an in-process server on loopback.

use std::path::{Path, PathBuf};
use std::process::Output;
use std::time::Duration;

use diskora_server::server::BoundServer;
use diskora_server::ServerConfig;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const TOKEN: &str = "cli-test-token-0123456789abcdefghijklmnopqrstuvwxyz";
const MAC: &str = "52:54:00:de:ad:01";

fn diskora(config: &Path, args: &[&str]) -> Output {
    std::process::Command::new(env!("CARGO_BIN_EXE_diskora"))
        .arg("--config")
        .arg(config)
        .args(args)
        .env_remove("DISKORA_CONFIG")
        .output()
        .unwrap()
}

fn stdout(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
}

fn restrict(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    let _ = path;
}

fn sha256_of(path: &Path) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(std::fs::read(path).unwrap())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

const KERNEL: &[u8] = b"kernel";
const INITRD: &[u8] = b"initrd";

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

async fn http_get(addr: std::net::SocketAddr, path: &str) -> String {
    let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
    stream
        .write_all(
            format!("GET {path} HTTP/1.1\r\nhost: x\r\nconnection: close\r\n\r\n").as_bytes(),
        )
        .await
        .unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).await.unwrap();
    response
}

struct Fixture {
    _dir: tempfile::TempDir,
    /// Shared by the in-process server and the CLI, as on a real host.
    config: PathBuf,
}

fn fixture() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let token = dir.path().join("admin.token");
    std::fs::write(&token, TOKEN).unwrap();
    restrict(&token);
    let kernel = dir.path().join("vmlinuz");
    let initrd = dir.path().join("initrd");
    std::fs::write(&kernel, KERNEL).unwrap();
    std::fs::write(&initrd, INITRD).unwrap();

    let admin_port = free_port();
    let boot_port = free_port();
    let toml = format!(
        r#"
[admin]
listen = "127.0.0.1:{admin_port}"
token_file = {token:?}

[catalog]
path = {catalog:?}

[boot]
mode = "proxy"
interface = "lo"
subnet = "127.0.0.0/8"
boot_address = "127.0.0.1"
http_port = {boot_port}

[profiles.linux-diagnostic]
kernel = {{ path = {kernel:?}, sha256 = "{ksum}" }}
initrd = {{ path = {initrd:?}, sha256 = "{isum}" }}
"#,
        catalog = dir.path().join("catalog.db"),
        ksum = sha256_of(&kernel),
        isum = sha256_of(&initrd),
    );
    let config = dir.path().join("diskora.toml");
    std::fs::write(&config, toml).unwrap();
    Fixture { _dir: dir, config }
}

#[test]
fn config_check_exit_codes() {
    let dir = tempfile::tempdir().unwrap();
    let good = dir.path().join("good.toml");
    std::fs::write(&good, "[catalog]\npath = \"c.db\"\n").unwrap();
    let out = diskora(&good, &["config", "check"]);
    assert!(out.status.success(), "{out:?}");
    assert!(stdout(&out).contains("valid (boot mode: disabled)"));

    let bad = dir.path().join("bad.toml");
    std::fs::write(
        &bad,
        "[catalog]\npath = \"c.db\"\n[boot]\nmode = \"dedicated\"\ninterface = \"eth1\"\nsubnet = \"10.9.0.0/24\"\nboot_address = \"10.9.0.1\"\n",
    )
    .unwrap();
    let out = diskora(&bad, &["config", "check"]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("allow_dedicated_dhcp"));

    let missing = dir.path().join("missing.toml");
    assert!(!diskora(&missing, &["config", "check"]).status.success());
    assert!(
        !dir.path().join("c.db").exists(),
        "config check created state"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn operator_flow_discover_enroll_assign_boot() {
    let f = fixture();
    let config = ServerConfig::load_validated(&f.config).unwrap();
    let server = BoundServer::bind(&config).await.unwrap();
    let boot_addr = server.boot_addr().expect("boot listener");
    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
    let task = tokio::spawn(server.serve(async {
        let _ = stop_rx.await;
    }));

    let cli = f.config.clone();
    let run = move |args: &'static [&'static str]| {
        let cli = cli.clone();
        tokio::task::spawn_blocking(move || diskora(&cli, args))
    };

    let out = run(&["status"]).await.unwrap();
    assert!(out.status.success(), "{out:?}");
    assert!(stdout(&out).contains("status:  ready"));

    // First boot: unknown client is discovered and told to exit.
    let first = http_get(boot_addr, &format!("/boot/v1/clients/{MAC}.ipxe")).await;
    assert!(first.starts_with("HTTP/1.1 200"), "{first}");
    assert!(first.trim_end().ends_with("exit"), "{first}");

    let out = run(&["--json", "clients", "list"]).await.unwrap();
    let list: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let id = list["clients"][0]["id"].as_str().unwrap().to_owned();
    assert_eq!(list["clients"][0]["state"], "discovered");

    let cli = f.config.clone();
    let id2 = id.clone();
    let assign_early = tokio::task::spawn_blocking(move || {
        diskora(&cli, &["clients", "assign", &id2, "linux-diagnostic"])
    })
    .await
    .unwrap();
    assert!(!assign_early.status.success());
    assert!(String::from_utf8_lossy(&assign_early.stderr).contains("409"));

    let cli = f.config.clone();
    let id2 = id.clone();
    let out = tokio::task::spawn_blocking(move || {
        let enroll = diskora(&cli, &["clients", "enroll", &id2]);
        let assign = diskora(&cli, &["clients", "assign", &id2, "linux-diagnostic"]);
        (enroll, assign)
    })
    .await
    .unwrap();
    assert!(out.0.status.success(), "{:?}", out.0);
    assert!(out.1.status.success(), "{:?}", out.1);
    assert!(stdout(&out.1).contains("linux-diagnostic"));

    // Second boot: diagnostic payload.
    let second = http_get(boot_addr, &format!("/boot/v1/clients/{MAC}.ipxe")).await;
    assert!(second.contains("kernel http://127.0.0.1:"), "{second}");
    assert!(second.trim_end().ends_with("boot"), "{second}");

    stop_tx.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}
