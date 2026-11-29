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

#[tokio::test(flavor = "multi_thread")]
async fn operator_flow_system_disk() {
    let f = fixture();
    let dir = f.config.parent().unwrap().to_path_buf();
    let mut toml = std::fs::read_to_string(&f.config).unwrap();
    toml.push_str(
        r#"
[storage]
portal = "127.0.0.1:3260"
initiator_prefix = "iqn.2026-11.invalid.diskora"
"#,
    );
    std::fs::write(&f.config, toml).unwrap();
    let mut image = vec![0u8; 32 * 1024];
    image[510] = 0x55;
    image[511] = 0xAA;
    let source = dir.join("win11.img");
    std::fs::write(&source, &image).unwrap();

    let fake = std::sync::Arc::new(diskora_storage::fake::FakeStorage::new());
    let config = ServerConfig::load_validated(&f.config).unwrap();
    let server = BoundServer::bind_with_storage(&config, Some(fake.clone()))
        .await
        .unwrap();
    let boot_addr = server.boot_addr().expect("boot listener");
    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
    let task = tokio::spawn(server.serve(async {
        let _ = stop_rx.await;
    }));

    let cli = f.config.clone();
    let run = move |args: Vec<String>| {
        let cli = cli.clone();
        tokio::task::spawn_blocking(move || {
            let args: Vec<&str> = args.iter().map(String::as_str).collect();
            diskora(&cli, &args)
        })
    };
    let ok = |out: Output| {
        assert!(out.status.success(), "{out:?}");
        out
    };
    let s = |v: &[&str]| v.iter().map(|a| (*a).to_owned()).collect::<Vec<_>>();

    let out = ok(run(s(&["status"])).await.unwrap());
    assert!(stdout(&out).contains("storage: ok"), "{}", stdout(&out));
    ok(run(s(&["images", "create", "win11"])).await.unwrap());
    let out = ok(run(vec![
        "images".into(),
        "import".into(),
        "win11".into(),
        source.display().to_string(),
        "--os-build".into(),
        "26100.1".into(),
    ])
    .await
    .unwrap());
    assert!(
        stdout(&out).contains("state:    succeeded"),
        "{}",
        stdout(&out)
    );
    ok(run(s(&["images", "publish", "win11", "1"])).await.unwrap());
    let out = ok(run(s(&["images", "show", "win11"])).await.unwrap());
    assert!(stdout(&out).contains("published: v1"), "{}", stdout(&out));
    assert!(stdout(&out).contains("26100.1"));

    // Discover, enroll, assign system-disk, boot.
    http_get(boot_addr, &format!("/boot/v1/clients/{MAC}.ipxe")).await;
    let out = run(s(&["--json", "clients", "list"])).await.unwrap();
    let list: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let id = list["clients"][0]["id"].as_str().unwrap().to_owned();
    ok(run(vec!["clients".into(), "enroll".into(), id.clone()])
        .await
        .unwrap());
    let out = ok(run(vec![
        "clients".into(),
        "assign".into(),
        id.clone(),
        "system-disk".into(),
        "--image".into(),
        "win11".into(),
        "--writeback".into(),
        "persistent".into(),
    ])
    .await
    .unwrap());
    assert!(
        stdout(&out).contains("system-disk (persistent)"),
        "{}",
        stdout(&out)
    );

    let script = http_get(boot_addr, &format!("/boot/v1/clients/{MAC}.ipxe")).await;
    assert!(
        script.contains("sanboot --keep iscsi:127.0.0.1::::iqn.2026-11.invalid.diskora:dsk-c-"),
        "{script}"
    );
    let out = ok(run(vec!["clients".into(), "session".into(), id.clone()])
        .await
        .unwrap());
    assert!(stdout(&out).contains("persistent"), "{}", stdout(&out));
    assert!(
        stdout(&out).contains("logged in: nobody"),
        "{}",
        stdout(&out)
    );

    // GameDisk: a game image on LUN 1, then GameSync update, schedule, rollback.
    let game: Vec<u8> = (0..256 * 1024).map(|i| (i / 31) as u8).collect();
    let game_src = dir.join("steam.img");
    std::fs::write(&game_src, &game).unwrap();
    let path = |p: &std::path::Path| p.display().to_string();
    ok(run(s(&["images", "create", "steam", "--kind", "game"]))
        .await
        .unwrap());
    ok(run(vec![
        "images".into(),
        "import".into(),
        "steam".into(),
        path(&game_src),
    ])
    .await
    .unwrap());
    ok(run(s(&["images", "publish", "steam", "1"])).await.unwrap());
    let out = ok(run(vec![
        "games".into(),
        "assign".into(),
        id.clone(),
        "steam".into(),
        "--lun".into(),
        "1".into(),
    ])
    .await
    .unwrap());
    assert!(stdout(&out).contains("steam"), "{}", stdout(&out));
    let script = http_get(boot_addr, &format!("/boot/v1/clients/{MAC}.ipxe")).await;
    assert!(
        script.contains("game steam v1 (disposable) on LUN 1"),
        "{script}"
    );
    let out = ok(run(vec!["games".into(), "list".into(), id.clone()])
        .await
        .unwrap());
    assert!(stdout(&out).contains("dsk-g-"), "{}", stdout(&out));

    let mut patched = game.clone();
    patched[100_000] ^= 1;
    let patched_src = dir.join("steam-patched.img");
    std::fs::write(&patched_src, &patched).unwrap();
    let out = ok(run(vec![
        "--json".into(),
        "images".into(),
        "update".into(),
        "steam".into(),
        path(&patched_src),
    ])
    .await
    .unwrap());
    let job: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(job["result"]["written_bytes"], 64 * 1024, "{job}");
    let at = utc_in(30 * 86_400);
    let out = ok(run(s(&["images", "publish", "steam", "2", "--at", &at]))
        .await
        .unwrap());
    let expected = format!("not before: {}.000Z", at.trim_end_matches('Z'));
    assert!(stdout(&out).contains(&expected), "{}", stdout(&out));
    let out = run(s(&["images", "publish", "steam", "2", "--at", "yesterday"]))
        .await
        .unwrap();
    assert!(!out.status.success());
    ok(run(s(&["images", "publish", "steam", "2"])).await.unwrap());
    ok(run(s(&["images", "rollback", "steam"])).await.unwrap());
    let out = ok(run(s(&["images", "show", "steam"])).await.unwrap());
    assert!(stdout(&out).contains("published: v1"), "{}", stdout(&out));
    assert!(stdout(&out).contains("rollback"), "{}", stdout(&out));

    let out = ok(run(vec!["clients".into(), "reset".into(), id.clone()])
        .await
        .unwrap());
    assert!(stdout(&out).contains("\"reset\":true"), "{}", stdout(&out));
    assert!(fake.targets().is_empty());
    let out = ok(run(s(&["storage", "orphans"])).await.unwrap());
    assert!(stdout(&out).contains("no orphan volumes"));
    let out = ok(run(s(&["jobs", "list"])).await.unwrap());
    assert!(stdout(&out).contains("client.reset"));

    // A refused job exits nonzero with the stable error code.
    let out = run(s(&["images", "retire", "win11", "1"])).await.unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("version_in_use"));

    stop_tx.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(15), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

/// `YYYY-MM-DDTHH:MM:SSZ`, `secs` from now (civil-from-days, proleptic Gregorian).
fn utc_in(secs: u64) -> String {
    let t = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
        + secs;
    let (days, rem) = (i64::try_from(t / 86_400).unwrap(), t % 86_400);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}

/// The CLI against a TLS admin listener: it trusts the server's own
/// certificate from the config, and the bootstrap token can be rotated
/// while the server runs.
#[tokio::test(flavor = "multi_thread")]
async fn tls_admin_and_bootstrap_rotation() {
    let dir = tempfile::tempdir().unwrap();
    let token = dir.path().join("admin.token");
    std::fs::write(&token, TOKEN).unwrap();
    restrict(&token);
    let cert = dir.path().join("admin.crt");
    let key = dir.path().join("admin.key");
    let config = dir.path().join("diskora.toml");
    let port = free_port();
    std::fs::write(
        &config,
        format!(
            "[admin]\nlisten = \"127.0.0.1:{port}\"\ntoken_file = {token:?}\n\
             tls = {{ cert_file = {cert:?}, key_file = {key:?} }}\n\
             [catalog]\npath = {:?}\n",
            dir.path().join("catalog.db")
        ),
    )
    .unwrap();

    let made = diskora(
        &config,
        &[
            "tls",
            "self-signed",
            "--cert",
            cert.to_str().unwrap(),
            "--key",
            key.to_str().unwrap(),
            "--san",
            "diskora.lan",
        ],
    );
    assert!(
        made.status.success(),
        "{}",
        String::from_utf8_lossy(&made.stderr)
    );
    assert!(stdout(&made).contains("127.0.0.1"));
    // Never overwrites.
    let again = diskora(
        &config,
        &[
            "tls",
            "self-signed",
            "--cert",
            cert.to_str().unwrap(),
            "--key",
            key.to_str().unwrap(),
            "--san",
            "x",
        ],
    );
    assert!(!again.status.success());

    let server_config = ServerConfig::load_validated(&config).unwrap();
    let server = BoundServer::bind(&server_config).await.unwrap();
    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    let task = tokio::spawn(server.serve(async {
        let _ = rx.await;
    }));

    let status = tokio::task::spawn_blocking({
        let config = config.clone();
        move || diskora(&config, &["status"])
    })
    .await
    .unwrap();
    assert!(
        status.status.success(),
        "{}",
        String::from_utf8_lossy(&status.stderr)
    );
    assert!(stdout(&status).contains("status:  ready"));

    let rotated = diskora(&config, &["token", "rotate-bootstrap"]);
    assert!(
        rotated.status.success(),
        "{}",
        String::from_utf8_lossy(&rotated.stderr)
    );
    let new_token = std::fs::read_to_string(&token).unwrap().trim().to_owned();
    assert_ne!(new_token, TOKEN);
    // Within the server's reload interval the new token works and the old
    // one does not.
    tokio::time::sleep(Duration::from_secs(6)).await;
    let ok = tokio::task::spawn_blocking({
        let config = config.clone();
        move || diskora(&config, &["clients", "list"])
    })
    .await
    .unwrap();
    assert!(
        ok.status.success(),
        "{}",
        String::from_utf8_lossy(&ok.stderr)
    );
    let old_file = dir.path().join("old.token");
    std::fs::write(&old_file, TOKEN).unwrap();
    restrict(&old_file);
    let refused = tokio::task::spawn_blocking({
        let config = config.clone();
        let old = old_file.clone();
        move || {
            std::process::Command::new(env!("CARGO_BIN_EXE_diskora"))
                .arg("--config")
                .arg(&config)
                .arg("--token-file")
                .arg(&old)
                .args(["clients", "list"])
                .env_remove("DISKORA_CONFIG")
                .output()
                .unwrap()
        }
    })
    .await
    .unwrap();
    assert!(!refused.status.success());
    assert!(
        String::from_utf8_lossy(&refused.stderr).contains("401"),
        "{}",
        String::from_utf8_lossy(&refused.stderr)
    );

    tx.send(()).unwrap();
    task.await.unwrap().unwrap();
}
