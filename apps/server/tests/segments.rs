//! v0.8.0 multi-segment boot: validation of `[[boot.segments]]`, and one
//! boot listener per segment whose scripts point at its own address.

mod common;

use common::Lab;
use diskora_server::server::BoundServer;
use diskora_server::ServerConfig;

const PRIMARY: &str = r#"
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
"#;

fn with_segment(segment: &str) -> Result<(), String> {
    ServerConfig::from_toml(&format!("{PRIMARY}\n[[boot.segments]]\n{segment}"))
        .map_err(|e| e.to_string())?
        .validate()
        .map_err(|e| e.to_string())
}

#[test]
fn segments_are_validated_like_the_primary_and_against_each_other() {
    let ok = r#"name = "vlan20"
mode = "dedicated"
interface = "enp3s0.20"
vlan = 20
subnet = "192.168.80.0/24"
boot_address = "192.168.80.10"
allow_dedicated_dhcp = true
lease_range = { start = "192.168.80.100", end = "192.168.80.150" }"#;
    with_segment(ok).unwrap();

    let cases = [
        (
            ok.replace("allow_dedicated_dhcp = true", ""),
            "allow_dedicated_dhcp",
        ),
        (
            ok.replace("enp3s0.20", "enp3s0"),
            "already used by segment \"primary\"",
        ),
        (ok.replace("192.168.80.10\"", "192.168.50.10\""), "outside"),
        (
            ok.replace("192.168.80.0/24", "192.168.0.0/16")
                .replace("192.168.80.10\"", "192.168.81.10\"")
                .replace("192.168.80.100", "192.168.81.100")
                .replace("192.168.80.150", "192.168.81.150"),
            "overlaps",
        ),
        (ok.replace("vlan = 20", "vlan = 5000"), "vlan"),
        (ok.replace("\"vlan20\"", "\"primary\""), "name"),
        (ok.replace("\"vlan20\"", "\"Bad Name\""), "name"),
        (
            ok.replace("mode = \"dedicated\"", "mode = \"disabled\""),
            "proxy or dedicated",
        ),
    ];
    for (segment, needle) in cases {
        let err = with_segment(&segment).unwrap_err();
        assert!(err.contains(needle), "{needle}: {err}");
        if needle != "name" {
            assert!(err.contains("vlan20") || err.contains("primary"), "{err}");
        }
    }

    // Segments need the primary segment.
    let disabled = PRIMARY.replace("mode = \"proxy\"", "mode = \"disabled\"");
    let err = ServerConfig::from_toml(&format!("{disabled}\n[[boot.segments]]\n{ok}"))
        .unwrap()
        .validate()
        .unwrap_err()
        .to_string();
    assert!(err.contains("primary [boot]"), "{err}");

    // Two segments with one name.
    let twice = format!(
        "{PRIMARY}\n[[boot.segments]]\n{ok}\n[[boot.segments]]\n{}",
        ok.replace("enp3s0.20", "enp3s0.30")
            .replace("192.168.80", "192.168.90")
    );
    let err = ServerConfig::from_toml(&twice)
        .unwrap()
        .validate()
        .unwrap_err()
        .to_string();
    assert!(err.contains("two boot segments"), "{err}");
}

async fn get(addr: std::net::SocketAddr, path: &str) -> String {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
    s.write_all(format!("GET {path} HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n").as_bytes())
        .await
        .unwrap();
    let mut out = String::new();
    s.read_to_string(&mut out).await.unwrap();
    out
}

#[tokio::test]
async fn each_segment_listens_on_its_own_address_and_points_at_it() {
    let lab = Lab::new();
    let token = lab.write_token();
    std::fs::write(lab.path("k"), b"kernel").unwrap();
    std::fs::write(lab.path("i"), b"initrd").unwrap();
    let sha = |b: &[u8]| -> String {
        use sha2::{Digest, Sha256};
        Sha256::digest(b)
            .iter()
            .map(|x| format!("{x:02x}"))
            .collect()
    };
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
[boot]
mode = "proxy"
interface = "lo"
subnet = "127.0.1.0/24"
boot_address = "127.0.1.10"
http_port = {port}
[[boot.segments]]
name = "second"
mode = "proxy"
interface = "lo2"
vlan = 30
subnet = "127.0.2.0/24"
boot_address = "127.0.2.10"
[profiles.linux-diagnostic]
kernel = {{ path = {k:?}, sha256 = "{ks}" }}
initrd = {{ path = {i:?}, sha256 = "{is}" }}
"#,
        catalog = lab.catalog(),
        k = lab.path("k"),
        i = lab.path("i"),
        ks = sha(b"kernel"),
        is = sha(b"initrd"),
    ))
    .unwrap();
    let server = match BoundServer::bind(&config).await {
        Ok(s) => s,
        // Some hosts route only 127.0.0.1; nothing to test there.
        Err(e) if e.to_string().contains("cannot bind") => return,
        Err(e) => panic!("{e}"),
    };
    let addrs = server.boot_addrs().to_vec();
    assert_eq!(addrs.len(), 2);
    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    let task = tokio::spawn(server.serve(async {
        let _ = rx.await;
    }));
    let first = get(addrs[0], "/boot/v1/entry.ipxe").await;
    let second = get(addrs[1], "/boot/v1/entry.ipxe").await;
    assert!(
        first.contains(&format!("http://127.0.1.10:{port}/boot/v1/clients/")),
        "{first}"
    );
    assert!(
        second.contains(&format!("http://127.0.2.10:{port}/boot/v1/clients/")),
        "{second}"
    );
    // The catalog is shared: a client discovered on one segment is known on the other.
    get(addrs[1], "/boot/v1/clients/52:54:00:00:08:01.ipxe").await;
    let store = diskora_server::db::ClientStore::open(&lab.catalog())
        .await
        .unwrap();
    assert_eq!(store.count().await.unwrap(), 1);
    tx.send(()).unwrap();
    task.await.unwrap().unwrap();
}
