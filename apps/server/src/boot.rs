//! Boot policy: which iPXE script a client gets, and the boot listener that
//! serves scripts and checksum-pinned artifacts.
//!
//! The boot listener carries no admin routes. Clients on the boot segment are
//! unauthenticated, so everything here is read-only apart from recording that
//! a well-formed MAC was seen.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use axum::body::HttpBody;
use axum::extract::{ConnectInfo, Path, Request, State};
use axum::http::{header, HeaderValue, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::Router;
use bytes::Bytes;
use sha2::{Digest, Sha256};

use crate::config::{ArtifactConfig, DiagnosticProfileConfig, ServerConfig};
use crate::db::{ClientState, ClientStore, Profile, StoreError};
use crate::mac::MacAddress;

/// Diagnostic payloads are a kernel and a small initramfs; refuse anything
/// that would make holding them in memory unreasonable.
const MAX_ARTIFACT_BYTES: u64 = 512 * 1024 * 1024;

#[derive(Debug, thiserror::Error)]
pub enum BootError {
    #[error("cannot read {name} artifact {path}: {source}")]
    ArtifactRead {
        name: &'static str,
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("{name} artifact {path} is larger than {MAX_ARTIFACT_BYTES} bytes")]
    ArtifactTooLarge { name: &'static str, path: PathBuf },
    #[error("{name} artifact {path} has sha256 {actual}, expected {expected}")]
    ChecksumMismatch {
        name: &'static str,
        path: PathBuf,
        expected: String,
        actual: String,
    },
    #[error("boot is enabled but no linux-diagnostic profile is configured")]
    ProfileUnavailable,
    #[error(transparent)]
    Store(#[from] StoreError),
}

/// A file whose bytes were hashed and matched the configured checksum. The
/// bytes are kept in memory so what is served is exactly what was verified.
#[derive(Debug, Clone)]
pub struct VerifiedArtifact {
    pub sha256: String,
    pub bytes: Bytes,
}

impl VerifiedArtifact {
    pub fn load(name: &'static str, config: &ArtifactConfig) -> Result<Self, BootError> {
        let read_err = |source| BootError::ArtifactRead {
            name,
            path: config.path.clone(),
            source,
        };
        let len = std::fs::metadata(&config.path).map_err(read_err)?.len();
        if len > MAX_ARTIFACT_BYTES {
            return Err(BootError::ArtifactTooLarge {
                name,
                path: config.path.clone(),
            });
        }
        let bytes = std::fs::read(&config.path).map_err(read_err)?;
        let actual = hex(&Sha256::digest(&bytes));
        if actual != config.sha256 {
            return Err(BootError::ChecksumMismatch {
                name,
                path: config.path.clone(),
                expected: config.sha256.clone(),
                actual,
            });
        }
        Ok(Self {
            sha256: actual,
            bytes: Bytes::from(bytes),
        })
    }
}

#[derive(Debug, Clone)]
pub struct DiagnosticPayload {
    pub kernel: VerifiedArtifact,
    pub initrd: VerifiedArtifact,
    pub cmdline: String,
}

impl DiagnosticPayload {
    pub fn load(config: &DiagnosticProfileConfig) -> Result<Self, BootError> {
        Ok(Self {
            kernel: VerifiedArtifact::load("kernel", &config.kernel)?,
            initrd: VerifiedArtifact::load("initrd", &config.initrd)?,
            cmdline: config.cmdline.clone(),
        })
    }
}

pub struct BootService {
    store: ClientStore,
    base_url: String,
    diagnostic: Option<DiagnosticPayload>,
}

impl BootService {
    /// `base_url` is how clients reach the boot listener, e.g.
    /// `http://192.168.50.10:8080`.
    pub fn new(
        store: ClientStore,
        base_url: impl Into<String>,
        diagnostic: Option<DiagnosticPayload>,
    ) -> Self {
        Self {
            store,
            base_url: base_url.into().trim_end_matches('/').to_owned(),
            diagnostic,
        }
    }

    /// Builds the service from validated configuration, verifying artifacts.
    pub fn from_config(store: ClientStore, config: &ServerConfig) -> Result<Self, BootError> {
        let boot = config
            .enabled_boot()
            .ok()
            .flatten()
            .ok_or(BootError::ProfileUnavailable)?;
        let profile = config
            .profiles
            .linux_diagnostic
            .as_ref()
            .ok_or(BootError::ProfileUnavailable)?;
        Ok(Self::new(
            store,
            boot.base_url(),
            Some(DiagnosticPayload::load(profile)?),
        ))
    }

    /// The iPXE script for `mac`. Records first sight of the client. Only an
    /// enrolled client assigned `linux-diagnostic` gets a payload; everyone
    /// else gets a script that exits back to firmware.
    pub async fn script_for(&self, mac: MacAddress) -> Result<String, BootError> {
        let client = self.store.discover(mac).await?;
        match (client.state, client.profile) {
            (ClientState::Enrolled, Some(Profile::LinuxDiagnostic)) => {
                let payload = self
                    .diagnostic
                    .as_ref()
                    .ok_or(BootError::ProfileUnavailable)?;
                tracing::info!(client.id = %client.id, %mac, "serving linux-diagnostic script");
                Ok(self.diagnostic_script(mac, payload))
            }
            (state, _) => {
                tracing::info!(client.id = %client.id, %mac, ?state, "client not assigned; serving exit script");
                Ok(exit_script(mac))
            }
        }
    }

    /// Entry script for chainloaded iPXE: re-requests by the booting NIC's
    /// MAC so a single DHCP filename works for every client.
    pub fn entry_script(&self) -> String {
        format!(
            "#!ipxe\nchain --autofree {base}/boot/v1/clients/${{netX/mac}}.ipxe || exit\n",
            base = self.base_url
        )
    }

    fn diagnostic_script(&self, mac: MacAddress, payload: &DiagnosticPayload) -> String {
        let base = &self.base_url;
        let cmdline = if payload.cmdline.is_empty() {
            String::new()
        } else {
            format!(" {}", payload.cmdline)
        };
        format!(
            "#!ipxe\n\
             echo Diskora: booting linux-diagnostic for {mac}\n\
             # kernel sha256 {ksum}\n\
             # initrd sha256 {isum}\n\
             kernel {base}/boot/v1/artifacts/linux-diagnostic/kernel initrd=initrd{cmdline}\n\
             initrd --name initrd {base}/boot/v1/artifacts/linux-diagnostic/initrd\n\
             boot\n",
            ksum = payload.kernel.sha256,
            isum = payload.initrd.sha256,
        )
    }

    fn artifact(&self, name: &str) -> Option<&VerifiedArtifact> {
        let payload = self.diagnostic.as_ref()?;
        match name {
            "kernel" => Some(&payload.kernel),
            "initrd" => Some(&payload.initrd),
            _ => None,
        }
    }
}

fn exit_script(mac: MacAddress) -> String {
    format!("#!ipxe\necho Diskora: {mac} has no boot assignment\nexit\n")
}

pub fn boot_router(service: Arc<BootService>) -> Router {
    Router::new()
        .route("/boot/v1/entry.ipxe", get(entry))
        .route("/boot/v1/clients/{file}", get(client_script))
        .route("/boot/v1/artifacts/linux-diagnostic/{name}", get(artifact))
        .with_state(service)
        .layer(middleware::from_fn(access_log))
}

/// One log line per boot request: who asked for what, and what they got.
/// Physical runs have no serial console, so this log, rather than the client
/// console, ties a client's address to the scripts and artifacts it fetched.
async fn access_log(request: Request, next: Next) -> Response {
    let peer = request
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map_or_else(
            || "unknown".to_owned(),
            |ConnectInfo(addr)| addr.to_string(),
        );
    let path = request.uri().path().to_owned();
    let response = next.run(request).await;
    // Content-Length is filled in later by hyper; the body knows its size.
    let bytes = response.body().size_hint().exact();
    tracing::info!(
        %peer,
        path = %path.escape_debug(),
        status = response.status().as_u16(),
        bytes,
        "boot request"
    );
    response
}

async fn entry(State(service): State<Arc<BootService>>) -> Response {
    script_response(StatusCode::OK, service.entry_script())
}

async fn client_script(
    State(service): State<Arc<BootService>>,
    Path(file): Path<String>,
) -> Response {
    let Some(raw_mac) = file.strip_suffix(".ipxe") else {
        return script_response(StatusCode::NOT_FOUND, "#!ipxe\nexit\n".to_owned());
    };
    let Ok(mac) = MacAddress::parse(raw_mac) else {
        tracing::warn!(request = %file.escape_debug(), "rejected malformed MAC on boot listener");
        return script_response(StatusCode::BAD_REQUEST, "#!ipxe\nexit\n".to_owned());
    };
    match service.script_for(mac).await {
        Ok(script) => script_response(StatusCode::OK, script),
        Err(err) => {
            tracing::error!(%mac, error = %err, "cannot build boot script");
            script_response(StatusCode::SERVICE_UNAVAILABLE, exit_script(mac))
        }
    }
}

async fn artifact(State(service): State<Arc<BootService>>, Path(name): Path<String>) -> Response {
    match service.artifact(&name) {
        Some(artifact) => {
            let mut response = (StatusCode::OK, artifact.bytes.clone()).into_response();
            let headers = response.headers_mut();
            headers.insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/octet-stream"),
            );
            headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
            response
        }
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

fn script_response(status: StatusCode, body: String) -> Response {
    let mut response = (status, body).into_response();
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    bytes
        .iter()
        .fold(String::with_capacity(bytes.len() * 2), |mut s, b| {
            let _ = write!(s, "{b:02x}");
            s
        })
}
