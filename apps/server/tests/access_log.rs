//! The boot listener's access log. Its own test binary: tracing caches
//! callsite interest per process, so tests running without a subscriber in
//! the same binary would disable these log lines.

mod common;

use std::sync::Arc;

use common::Lab;
use diskora_server::boot::{boot_router, BootService, DiagnosticPayload};
use diskora_server::config::{ArtifactConfig, DiagnosticProfileConfig};
use sha2::{Digest, Sha256};

const INITRD: &[u8] = b"fake initramfs bytes";

fn artifact(lab: &Lab, name: &str, bytes: &[u8]) -> ArtifactConfig {
    std::fs::write(lab.path(name), bytes).unwrap();
    ArtifactConfig {
        path: lab.path(name),
        sha256: Sha256::digest(bytes)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect(),
    }
}

/// Captured tracing output, shared with the subscriber's writer.
#[derive(Clone, Default)]
struct Capture(Arc<std::sync::Mutex<Vec<u8>>>);

impl std::io::Write for Capture {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn boot_requests_are_logged_with_peer_address() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let capture = Capture::default();
    let writer = capture.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .finish();
    // Current-thread runtime: the spawned server runs on this thread too.
    let _guard = tracing::subscriber::set_default(subscriber);

    let lab = Lab::new();
    let payload = DiagnosticPayload::load(&DiagnosticProfileConfig {
        kernel: artifact(&lab, "vmlinuz", b"fake kernel bytes"),
        initrd: artifact(&lab, "initrd.img", INITRD),
        cmdline: String::new(),
    })
    .unwrap();
    let service = BootService::new(lab.store().await, "http://127.0.0.1:1", Some(payload));
    let router = boot_router(Arc::new(service));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(
            listener,
            router.into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .await
        .unwrap();
    });

    let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
    let local = stream.local_addr().unwrap();
    stream
        .write_all(
            b"GET /boot/v1/artifacts/linux-diagnostic/initrd HTTP/1.1\r\n\
              host: x\r\nconnection: close\r\n\r\n",
        )
        .await
        .unwrap();
    let mut response = Vec::new();
    stream.read_to_end(&mut response).await.unwrap();
    assert!(response.starts_with(b"HTTP/1.1 200"));

    let logged = String::from_utf8(capture.0.lock().unwrap().clone()).unwrap();
    let line = logged
        .lines()
        .find(|l| l.contains("boot request"))
        .unwrap_or_else(|| panic!("no access log line in:\n{logged}"));
    assert!(line.contains(&format!("peer={local}")), "{line}");
    assert!(
        line.contains("path=/boot/v1/artifacts/linux-diagnostic/initrd"),
        "{line}"
    );
    assert!(line.contains("status=200"), "{line}");
    assert!(line.contains(&format!("bytes={}", INITRD.len())), "{line}");
}
