//! Boot policy: which iPXE script a client gets, and the boot listener that
//! serves scripts and checksum-pinned artifacts.
//!
//! The boot listener carries no admin routes. Clients on the boot segment are
//! unauthenticated. Apart from recording that a well-formed MAC was seen, the
//! only change a request can cause is preparing the storage session of an
//! enrolled client that an operator assigned `system-disk`.
//!
//! A system-disk script carries that client's iSCSI CHAP secret. The boot
//! segment is a trust boundary (see docs/lab/storage.md): the secret limits
//! which initiator may log in to which target; it does not protect the
//! segment itself.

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
use crate::storage::{BootPlan, SanbootTarget, StorageService};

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
    #[error("boot is enabled but neither a linux-diagnostic profile nor [storage] is configured")]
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
    storage: Option<Arc<StorageService>>,
    events: Option<Arc<crate::events::EventBus>>,
    max_discovered: Option<u32>,
}

/// A script and the status it is served with.
pub struct Script {
    pub status: StatusCode,
    pub body: String,
}

impl Script {
    fn ok(body: String) -> Self {
        Self {
            status: StatusCode::OK,
            body,
        }
    }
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
            storage: None,
            events: None,
            max_discovered: None,
        }
    }

    /// Enables system-disk boot through `storage`.
    #[must_use]
    pub fn with_storage(mut self, storage: Arc<StorageService>) -> Self {
        if self.events.is_none() {
            self.events = Some(storage.events.clone());
        }
        self.storage = Some(storage);
        self
    }

    /// Records new clients only while fewer than `cap` wait for enrollment.
    pub fn with_discovery_cap(mut self, cap: u32) -> Self {
        self.max_discovered = Some(cap);
        self
    }

    /// Publishes `client` events (first discovery) on `events`.
    pub fn with_events(mut self, events: Arc<crate::events::EventBus>) -> Self {
        self.events = Some(events);
        self
    }

    /// Builds the service from validated configuration, verifying artifacts.
    /// The diagnostic profile is optional when storage is configured.
    pub fn from_config(
        store: ClientStore,
        config: &ServerConfig,
        storage: Option<Arc<StorageService>>,
    ) -> Result<Self, BootError> {
        let boot = config
            .enabled_boot()
            .ok()
            .flatten()
            .ok_or(BootError::ProfileUnavailable)?;
        Self::for_segment(store, config, &boot, storage)
    }

    /// The boot service of one segment: its scripts point at that
    /// segment's own boot listener.
    pub fn for_segment(
        store: ClientStore,
        config: &ServerConfig,
        boot: &crate::config::EnabledBoot,
        storage: Option<Arc<StorageService>>,
    ) -> Result<Self, BootError> {
        let diagnostic = match (&config.profiles.linux_diagnostic, &storage) {
            (Some(profile), _) => Some(DiagnosticPayload::load(profile)?),
            (None, Some(_)) => None,
            (None, None) => return Err(BootError::ProfileUnavailable),
        };
        let mut service = Self::new(store, boot.base_url(), diagnostic);
        service.max_discovered = Some(config.boot.max_discovered);
        Ok(match storage {
            Some(storage) => service.with_storage(storage),
            None => service,
        })
    }

    /// The iPXE script for `mac`. Records first sight of the client. Only an
    /// enrolled client with an assignment gets a payload; everyone else gets
    /// a script that exits back to firmware.
    pub async fn script_for(&self, mac: MacAddress) -> Result<String, BootError> {
        Ok(self.respond(mac).await?.body)
    }

    /// Finds or records the client for `mac`, auditing first sight. `None`
    /// when the discovery cap refused a new client.
    async fn discover(&self, mac: MacAddress) -> Result<Option<crate::db::Client>, BootError> {
        let Some((client, new)) = self.store.discover_capped(mac, self.max_discovered).await?
        else {
            tracing::warn!(%mac, cap = ?self.max_discovered,
                "not recording a new client: too many clients are waiting for enrollment");
            return Ok(None);
        };
        if new {
            tracing::info!(client.id = %client.id, %mac, "client discovered");
            if let Some(events) = &self.events {
                events.publish("client", client.id, "discovered", Some(mac.to_string()));
            }
            let _ = crate::storage::catalog::Catalog::new(self.store.pool().clone())
                .audit(
                    crate::storage::BOOT_ACTOR,
                    "client.discover",
                    &crate::storage::client_resource(client.id),
                    "succeeded",
                    &uuid::Uuid::new_v4().to_string(),
                    None,
                    Some(&mac.to_string()),
                )
                .await;
        }
        Ok(Some(client))
    }

    /// The GRUB script for `mac`, for UEFI Secure Boot clients that reach
    /// Diskora through a signed shim and GRUB instead of iPXE. Only the
    /// Linux diagnostic profile can boot this way: GRUB has no iSCSI, so a
    /// system-disk client is told why and sent back to firmware.
    pub async fn respond_grub(&self, mac: MacAddress) -> Result<Script, BootError> {
        let Some(client) = self.discover(mac).await? else {
            return Ok(Script::ok(grub_exit(&format!(
                "{mac} not recorded; too many clients await enrollment"
            ))));
        };
        match (client.state, client.profile) {
            (ClientState::Enrolled, Some(Profile::LinuxDiagnostic)) => {
                let Some(payload) = self.diagnostic.as_ref() else {
                    return Ok(Script::ok(grub_exit(&format!(
                        "{mac} has no boot assignment"
                    ))));
                };
                tracing::info!(client.id = %client.id, %mac, "serving linux-diagnostic GRUB script");
                let host = self.base_url.trim_start_matches("http://");
                let cmdline = if payload.cmdline.is_empty() {
                    String::new()
                } else {
                    format!(" {}", payload.cmdline)
                };
                Ok(Script::ok(format!(
                    "echo \"Diskora: booting linux-diagnostic for {mac}\"\n\
                     # kernel sha256 {ksum}\n\
                     # initrd sha256 {isum}\n\
                     linux (http,{host})/boot/v1/artifacts/linux-diagnostic/kernel{cmdline}\n\
                     initrd (http,{host})/boot/v1/artifacts/linux-diagnostic/initrd\n\
                     boot\n",
                    ksum = payload.kernel.sha256,
                    isum = payload.initrd.sha256,
                )))
            }
            (ClientState::Enrolled, Some(Profile::SystemDisk)) => {
                tracing::warn!(client.id = %client.id, %mac,
                    "system-disk client reached the GRUB path; it needs iPXE");
                Ok(Script::ok(grub_exit(&format!(
                    "{mac} is assigned a system disk, which boots through iPXE; this segment \
                     serves the Secure Boot (shim and GRUB) path"
                ))))
            }
            (state, _) => {
                tracing::info!(client.id = %client.id, %mac, ?state, "client not assigned; serving GRUB exit");
                Ok(Script::ok(grub_exit(&format!(
                    "{mac} has no boot assignment"
                ))))
            }
        }
    }

    /// Like [`Self::script_for`], with the HTTP status to serve it with.
    pub async fn respond(&self, mac: MacAddress) -> Result<Script, BootError> {
        let Some(client) = self.discover(mac).await? else {
            return Ok(Script::ok(format!(
                "#!ipxe
echo Diskora: {mac} not recorded; too many clients await enrollment
exit
"
            )));
        };
        match (client.state, client.profile) {
            (ClientState::Enrolled, Some(Profile::LinuxDiagnostic)) => {
                let Some(payload) = self.diagnostic.as_ref() else {
                    tracing::warn!(client.id = %client.id, %mac,
                        "linux-diagnostic assigned but no payload is configured; serving exit script");
                    return Ok(Script::ok(exit_script(mac)));
                };
                tracing::info!(client.id = %client.id, %mac, "serving linux-diagnostic script");
                Ok(Script::ok(self.diagnostic_script(mac, payload)))
            }
            (ClientState::Enrolled, Some(Profile::SystemDisk)) => {
                let Some(storage) = &self.storage else {
                    tracing::warn!(client.id = %client.id, %mac,
                        "system-disk assigned but storage is not configured; serving exit script");
                    return Ok(Script::ok(exit_script(mac)));
                };
                Ok(match storage.prepare_boot(&client).await {
                    BootPlan::Sanboot(target) => {
                        tracing::info!(client.id = %client.id, %mac, session = %target.session_id,
                            image = %target.image_name, version = target.version_number,
                            writeback = %target.writeback, target = %target.target_iqn,
                            games = target.games.len(), skipped = ?target.notes,
                            "serving system-disk script");
                        Script::ok(sanboot_script(mac, &target))
                    }
                    BootPlan::Retry {
                        reason,
                        after_seconds,
                    } => {
                        tracing::info!(client.id = %client.id, %mac, %reason, after_seconds,
                            "system-disk boot deferred; client will retry");
                        Script::ok(self.retry_script(mac, &reason, after_seconds))
                    }
                    BootPlan::Refuse(why) => {
                        tracing::warn!(client.id = %client.id, %mac, reason = %why,
                            "system-disk boot refused");
                        Script::ok(message_exit_script(mac, &why))
                    }
                    BootPlan::Unavailable(why) => {
                        tracing::error!(client.id = %client.id, %mac, reason = %why,
                            "system-disk storage unavailable");
                        Script {
                            status: StatusCode::SERVICE_UNAVAILABLE,
                            body: message_exit_script(mac, "storage is unavailable"),
                        }
                    }
                })
            }
            (state, _) => {
                tracing::info!(client.id = %client.id, %mac, ?state, "client not assigned; serving exit script");
                Ok(Script::ok(exit_script(mac)))
            }
        }
    }

    fn retry_script(&self, mac: MacAddress, why: &str, after: u32) -> String {
        format!(
            "#!ipxe\n\
             echo Diskora: {mac} waits {after}s: {why}\n\
             sleep {after}\n\
             chain --autofree --replace {base}/boot/v1/clients/{mac}.ipxe || exit\n",
            why = ipxe_text(why),
            base = self.base_url,
        )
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

/// GRUB: say why, then return to firmware.
fn grub_exit(why: &str) -> String {
    let why: String = why
        .chars()
        .filter(|c| !matches!(c, '"' | '\\' | '$'))
        .collect();
    format!("echo \"Diskora: {why}\"\nsleep 3\nexit\n")
}

/// The static `grub/grub.cfg` for the TFTP root of a Secure Boot segment.
/// Signed GRUB fetches it after shim, and it hands over to the boot
/// listener's per-client GRUB script.
pub fn grub_cfg(boot: &crate::config::EnabledBoot) -> String {
    format!(
        "# Diskora: rendered by `diskora boot grub-config`. Place at <tftp_root>/grub/grub.cfg.\n\
         set timeout=0\n\
         insmod http\n\
         source (http,{}:{})/boot/v1/clients/${{net_default_mac}}.grub\n\
         echo \"Diskora: no boot script from the server\"\n\
         sleep 3\n\
         exit\n",
        boot.boot_address, boot.http_port
    )
}

fn exit_script(mac: MacAddress) -> String {
    format!("#!ipxe\necho Diskora: {mac} has no boot assignment\nexit\n")
}

fn message_exit_script(mac: MacAddress, why: &str) -> String {
    format!(
        "#!ipxe\necho Diskora: {mac} cannot boot its system disk: {}\nexit\n",
        ipxe_text(why)
    )
}

/// Text safe to place after `echo`: printable ASCII without iPXE's expansion
/// and comment characters.
fn ipxe_text(s: &str) -> String {
    s.chars()
        .take(160)
        .map(|c| {
            if c.is_ascii_graphic() && !matches!(c, '$' | '{' | '}' | '#' | '\\') || c == ' ' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// `sanboot` from the client's private volume, with its initiator name and
/// one-way CHAP. `--keep` leaves the SAN device registered (and the iBFT in
/// place) for the operating system's own initiator.
fn sanboot_script(mac: MacAddress, t: &SanbootTarget) -> String {
    let port = if t.portal.port() == 3260 {
        String::new()
    } else {
        t.portal.port().to_string()
    };
    let uri = format!("iscsi:{}::{port}::{}", t.portal.ip(), t.target_iqn);
    // Game disks ride on the same target as LUNs 1 and up; the operating
    // system's initiator sees them through the session it takes over.
    let mut games = String::new();
    for g in &t.games {
        games.push_str(&format!(
            "echo Diskora: game {} v{} ({}) on LUN {}\n",
            ipxe_text(&g.image_name),
            g.version_number,
            g.writeback,
            g.lun
        ));
    }
    for note in &t.notes {
        games.push_str(&format!("echo Diskora: {}\n", ipxe_text(note)));
    }
    format!(
        "#!ipxe\n\
         echo Diskora: booting {image} v{version} ({writeback}) for {mac}\n\
         {games}\
         set initiator-iqn {initiator}\n\
         set username {user}\n\
         set password {secret}\n\
         sanboot --keep {uri} || goto failed\n\
         :failed\n\
         echo Diskora: sanboot of {uri} failed\n\
         exit\n",
        image = ipxe_text(&t.image_name),
        version = t.version_number,
        writeback = t.writeback,
        initiator = t.initiator_iqn,
        user = t.chap.user(),
        secret = t.chap.secret(),
    )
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
    let (raw_mac, grub) = match (file.strip_suffix(".ipxe"), file.strip_suffix(".grub")) {
        (Some(mac), _) => (mac, false),
        (None, Some(mac)) => (mac, true),
        (None, None) => return script_response(StatusCode::NOT_FOUND, "#!ipxe\nexit\n".to_owned()),
    };
    let Ok(mac) = MacAddress::parse(raw_mac) else {
        tracing::warn!(request = %file.escape_debug(), "rejected malformed MAC on boot listener");
        return script_response(StatusCode::BAD_REQUEST, "#!ipxe\nexit\n".to_owned());
    };
    let reply = if grub {
        service.respond_grub(mac).await
    } else {
        service.respond(mac).await
    };
    match reply {
        Ok(script) => script_response(script.status, script.body),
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

/// The boot router with request limits: per-address rate limiting (so a
/// flood of boot requests cannot become a flood of catalog writes) and a
/// request deadline.
pub fn limited(router: axum::Router) -> axum::Router {
    router
        .layer(axum::middleware::from_fn_with_state(
            // Twenty requests per second per address, bursts of forty: a
            // booting client makes a handful.
            Arc::new(crate::limits::Limiter::new(20.0, 40)),
            crate::limits::per_peer,
        ))
        .layer(tower_http::timeout::TimeoutLayer::with_status_code(
            axum::http::StatusCode::REQUEST_TIMEOUT,
            std::time::Duration::from_secs(30),
        ))
}
