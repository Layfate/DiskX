//! Startup: validate, open the catalog, bind listeners, serve until shutdown.

use std::future::{Future, IntoFuture};
use std::net::SocketAddr;
use std::sync::Arc;

use tokio::net::TcpListener;
use tokio::sync::watch;

use crate::api::{admin_router, AdminState, BootReadiness};
use crate::auth::{BootstrapToken, TokenError};
use crate::boot::{boot_router, BootService};
use crate::config::{ConfigError, ServerConfig};
use crate::db::{ClientStore, StoreError};
use crate::events::EventBus;
use crate::fleet::{FleetService, FleetSettings, UdpWake, WakeSender};
use crate::storage::StorageService;

#[derive(Debug, thiserror::Error)]
pub enum StartupError {
    #[error("invalid configuration: {0}")]
    Config(#[from] ConfigError),
    #[error(transparent)]
    Token(#[from] TokenError),
    #[error("catalog directory {} does not exist", .0.display())]
    CatalogDir(std::path::PathBuf),
    #[error("cannot open catalog: {0}")]
    Store(#[from] StoreError),
    #[error("cannot bind {listener} listener on {addr}: {source}")]
    Bind {
        listener: &'static str,
        addr: SocketAddr,
        source: std::io::Error,
    },
    #[error("{listener} listener failed: {source}")]
    Serve {
        listener: &'static str,
        source: std::io::Error,
    },
    #[error("[storage] needs Linux: the storage helper is reached over a Unix socket")]
    StorageUnsupported,
    #[error("alerts.webhook_url: {0}")]
    Webhook(String),
    #[error("{listener} TLS: {source}")]
    Tls {
        listener: &'static str,
        source: crate::tls::TlsError,
    },
}

/// A bound listener, plain or TLS.
pub enum Bound {
    Plain(TcpListener),
    Tls(crate::tls::TlsListener),
}

impl Bound {
    fn local_addr(&self) -> std::io::Result<SocketAddr> {
        match self {
            Self::Plain(l) => l.local_addr(),
            Self::Tls(l) => axum::serve::Listener::local_addr(l),
        }
    }

    /// Serves `router` with the peer address available as
    /// `ConnectInfo<SocketAddr>`.
    fn spawn(
        self,
        router: axum::Router,
        shutdown: impl Future<Output = ()> + Send + 'static,
    ) -> tokio::task::JoinHandle<std::io::Result<()>> {
        use axum::serve::ListenerExt;
        let service = router.into_make_service_with_connect_info::<SocketAddr>();
        match self {
            Self::Plain(l) => tokio::spawn(
                axum::serve(l, service)
                    .with_graceful_shutdown(shutdown)
                    .into_future(),
            ),
            Self::Tls(l) => tokio::spawn(
                axum::serve(l.tap_io(|_| {}), service)
                    .with_graceful_shutdown(shutdown)
                    .into_future(),
            ),
        }
    }
}

async fn bind_maybe_tls(
    listener: &'static str,
    addr: SocketAddr,
    tls: Option<&crate::config::TlsConfig>,
) -> Result<Bound, StartupError> {
    let tcp = bind(listener, addr).await?;
    match tls {
        None => Ok(Bound::Plain(tcp)),
        Some(tls) => {
            let resolver = crate::tls::ReloadingResolver::new(&tls.cert_file, &tls.key_file)
                .map_err(|source| StartupError::Tls { listener, source })?;
            let config = crate::tls::server_config(resolver);
            crate::tls::TlsListener::new(tcp, config)
                .map(Bound::Tls)
                .map_err(|source| StartupError::Serve { listener, source })
        }
    }
}

/// How long shutdown waits for job workers before leaving their jobs to the
/// next start's reconciliation.
const WORKER_GRACE: std::time::Duration = std::time::Duration::from_secs(10);

/// A server whose listeners are bound but not yet serving.
pub struct BoundServer {
    store: ClientStore,
    storage: Option<Arc<StorageService>>,
    events: Arc<EventBus>,
    /// For the periodic Doctor run that drives alerts.
    alert_state: AdminState,
    alert_interval: std::time::Duration,
    admin: (Bound, axum::Router),
    boot: Vec<(TcpListener, axum::Router)>,
    agents: Option<(Bound, axum::Router)>,
    admin_addr: SocketAddr,
    boot_addrs: Vec<SocketAddr>,
    agents_addr: Option<SocketAddr>,
}

impl BoundServer {
    /// Validates `config` before touching the network, then binds. With
    /// `[storage]` configured, the storage helper is reached at
    /// `storage.helper_socket`.
    pub async fn bind(config: &ServerConfig) -> Result<Self, StartupError> {
        config.validate()?;
        let backend: Option<Arc<dyn diskora_storage::Storage>> = match &config.storage {
            None => None,
            #[cfg(unix)]
            Some(storage) => Some(Arc::new(diskora_storage::HelperClient::new(
                storage.helper_socket.clone(),
            ))),
            #[cfg(not(unix))]
            Some(_) => return Err(StartupError::StorageUnsupported),
        };
        Self::bind_with_storage(config, backend).await
    }

    /// Like [`Self::bind`], with an explicit storage backend (tests use the
    /// in-memory one). `backend` is used only when `[storage]` is configured.
    pub async fn bind_with_storage(
        config: &ServerConfig,
        backend: Option<Arc<dyn diskora_storage::Storage>>,
    ) -> Result<Self, StartupError> {
        config.validate()?;
        let segments = config.enabled_segments()?;
        let token = BootstrapToken::load(&config.admin.token_file)?;
        if let Some(parent) = config.catalog.path.parent() {
            if !parent.as_os_str().is_empty() && !parent.exists() {
                return Err(StartupError::CatalogDir(parent.to_path_buf()));
            }
        }
        let store = ClientStore::open(&config.catalog.path).await?;
        let events = Arc::new(EventBus::new());

        let storage = match (&config.storage, backend) {
            (Some(storage_config), Some(backend)) => {
                let service = StorageService::with_events(
                    store.clone(),
                    backend,
                    storage_config.clone(),
                    events.clone(),
                );
                match service.recover_at_startup().await {
                    Ok(report) => tracing::info!(?report, "storage reconciled"),
                    Err(err) => tracing::error!(error = %err,
                        "storage reconciliation failed at startup; sessions are settled at their next boot"),
                }
                Some(service)
            }
            _ => None,
        };

        let built: Result<Vec<_>, _> = segments
            .iter()
            .map(|seg| {
                BootService::for_segment(store.clone(), config, seg, storage.clone())
                    .map(|service| (seg.clone(), Arc::new(service.with_events(events.clone()))))
            })
            .collect();
        let (readiness, boot_services) = match built {
            _ if segments.is_empty() => (BootReadiness::Disabled, Vec::new()),
            Ok(services) => (BootReadiness::Ready, services),
            Err(err) => {
                tracing::error!(error = %err, "boot configuration failed; boot listeners not started");
                (BootReadiness::Unavailable(err.to_string()), Vec::new())
            }
        };

        let settings = config
            .agents
            .as_ref()
            .map_or_else(FleetSettings::default, |a| FleetSettings {
                heartbeat_seconds: a.heartbeat_seconds,
                action_ttl_seconds: a.action_ttl_seconds,
            });
        // A client's segment is not recorded, so a wake goes out on all of
        // them; only the matching NIC reacts.
        let wake: Option<Box<dyn WakeSender>> = (!segments.is_empty()).then(|| {
            Box::new(crate::fleet::MultiWake(
                segments
                    .iter()
                    .map(|net| UdpWake {
                        from: net.boot_address,
                        broadcast: net.subnet.broadcast(),
                    })
                    .collect(),
            )) as Box<dyn WakeSender>
        });
        let fleet = FleetService::new(store.clone(), events.clone(), settings, wake);
        let webhook = match &config.alerts.webhook_url {
            None => None,
            Some(url) => Some(
                crate::alerts::Webhook::new(url, config.alerts.webhook_ca_file.as_deref())
                    .map_err(StartupError::Webhook)?,
            ),
        };
        let alerts =
            crate::alerts::AlertService::new(store.pool().clone(), events.clone(), webhook);
        let state = AdminState {
            operators: crate::access::OperatorStore::new(store.pool().clone()),
            store: store.clone(),
            token: Arc::new(token),
            auth_failures: Arc::new(crate::api::default_auth_limiter()),
            boot: Arc::new(readiness),
            storage: storage.clone(),
            fleet: fleet.clone(),
            events: events.clone(),
            config_summary: Arc::new(crate::api::config_summary(config)),
            backup: config.backup.clone().map(Arc::new),
            alerts,
        };
        let alert_state = state.clone();
        let admin_router = crate::api::with_ui(admin_router(state), &config.admin);
        let admin_listener =
            bind_maybe_tls("admin", config.admin.listen, config.admin.tls.as_ref()).await?;
        let admin_addr = admin_listener
            .local_addr()
            .map_err(|source| StartupError::Serve {
                listener: "admin",
                source,
            })?;

        let mut boot = Vec::new();
        let mut boot_addrs = Vec::new();
        for (net, service) in boot_services {
            let listener = bind("boot", net.listen_addr()).await?;
            boot_addrs.push(local_addr("boot", &listener)?);
            tracing::info!(
                segment = %net.name,
                mode = net.mode.as_str(),
                interface = %net.interface,
                vlan = ?net.vlan,
                "boot listener enabled"
            );
            boot.push((listener, crate::boot::limited(boot_router(service))));
        }

        let agents = match &config.agents {
            None => None,
            Some(agents) => {
                let listener = bind_maybe_tls("agent", agents.listen, agents.tls.as_ref()).await?;
                if agents.tls.is_none() {
                    tracing::warn!(addr = %agents.listen,
                        "agent listener enabled without TLS; keep it on an isolated management segment");
                }
                Some((listener, crate::agent_api::agent_router(fleet)))
            }
        };
        let agents_addr = agents
            .as_ref()
            .map(|(l, _)| l.local_addr())
            .transpose()
            .map_err(|source| StartupError::Serve {
                listener: "agent",
                source,
            })?;

        Ok(Self {
            store,
            storage,
            events,
            alert_state,
            alert_interval: std::time::Duration::from_secs(u64::from(
                config.alerts.interval_seconds,
            )),
            admin: (admin_listener, admin_router),
            boot,
            agents,
            admin_addr,
            boot_addrs,
            agents_addr,
        })
    }

    pub fn agents_addr(&self) -> Option<SocketAddr> {
        self.agents_addr
    }

    pub fn admin_addr(&self) -> SocketAddr {
        self.admin_addr
    }

    /// The primary segment's boot listener.
    pub fn boot_addr(&self) -> Option<SocketAddr> {
        self.boot_addrs.first().copied()
    }

    /// Every segment's boot listener, the primary first.
    pub fn boot_addrs(&self) -> &[SocketAddr] {
        &self.boot_addrs
    }

    /// Serves until `shutdown` resolves, then drains connections and closes
    /// the catalog.
    pub async fn serve(
        self,
        shutdown: impl Future<Output = ()> + Send + 'static,
    ) -> Result<(), StartupError> {
        let (tx, rx) = watch::channel(false);
        let wait = move |mut rx: watch::Receiver<bool>| async move {
            let _ = rx.wait_for(|stop| *stop).await;
        };

        tracing::info!(addr = %self.admin_addr, "admin listener ready");
        let (admin_listener, admin_router) = self.admin;
        let admin = admin_listener.spawn(admin_router, wait(rx.clone()));
        let workers = self
            .storage
            .as_ref()
            .map(|s| s.spawn_workers(rx.clone()))
            .unwrap_or_default();
        let agents = self
            .agents
            .map(|(listener, router)| listener.spawn(router, wait(rx.clone())));
        let boot: Vec<_> = self
            .boot
            .into_iter()
            .map(|(listener, router)| tokio::spawn(serve_boot(listener, router, wait(rx.clone()))))
            .collect();

        let alerts = {
            let state = self.alert_state.clone();
            let interval = self.alert_interval;
            let mut stop = rx.clone();
            tokio::spawn(async move {
                loop {
                    tokio::select! {
                        _ = stop.wait_for(|s| *s) => return,
                        () = tokio::time::sleep(interval) => {}
                    }
                    let report = crate::doctor::run(&state).await;
                    if let Err(err) = state.alerts.evaluate(&report).await {
                        tracing::error!(error = %err, "cannot record alerts");
                    }
                }
            })
        };

        // Every listener is bound and serving.
        crate::notify::notify("READY=1");
        shutdown.await;
        crate::notify::notify("STOPPING=1");
        tracing::info!("shutting down");
        alerts.abort();
        let _ = tx.send(true);
        self.events.close();
        for worker in workers {
            let abort = worker.abort_handle();
            if tokio::time::timeout(WORKER_GRACE, worker).await.is_err() {
                tracing::warn!(
                    "a job worker did not stop in time; its job is reconciled at the next start"
                );
                abort.abort();
            }
        }

        let admin_result = admin.await.expect("admin task panicked");
        let mut boot_result = Ok(());
        for task in boot {
            let result = task.await.expect("boot task panicked");
            if boot_result.is_ok() {
                boot_result = result;
            }
        }
        let agents_result = match agents {
            Some(task) => task.await.expect("agent task panicked"),
            None => Ok(()),
        };
        self.store.close().await;
        admin_result.map_err(|source| StartupError::Serve {
            listener: "admin",
            source,
        })?;
        boot_result.map_err(|source| StartupError::Serve {
            listener: "boot",
            source,
        })?;
        agents_result.map_err(|source| StartupError::Serve {
            listener: "agent",
            source,
        })?;
        Ok(())
    }
}

/// Serves the boot listener with hyper directly, for two things
/// `axum::serve` cannot do:
///
/// - Title-case response headers. GRUB's HTTP client matches
///   `Content-Length:` case-sensitively. Without it, GRUB reads until the
///   connection closes, which a keep-alive server never does.
/// - TCP keepalive on each connection ([`boot_keepalive`]).
///
/// No header-read timeout is set on purpose: closing an idle connection
/// with FIN would leave the server in TIME_WAIT on GRUB's reused 4-tuple.
async fn serve_boot(
    listener: TcpListener,
    router: axum::Router,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> std::io::Result<()> {
    use hyper_util::rt::TokioIo;
    use hyper_util::service::TowerToHyperService;
    use tower::Service;

    let mut make = router.into_make_service_with_connect_info::<SocketAddr>();
    let graceful = hyper_util::server::graceful::GracefulShutdown::new();
    tokio::pin!(shutdown);
    loop {
        let (stream, peer) = tokio::select! {
            () = &mut shutdown => break,
            accepted = listener.accept() => match accepted {
                Ok(conn) => conn,
                Err(err) => {
                    tracing::warn!(error = %err, "boot listener accept failed");
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                    continue;
                }
            },
        };
        let mut stream = stream;
        boot_keepalive(&mut stream);
        let service = match make.call(peer).await {
            Ok(service) => service,
            Err(never) => match never {},
        };
        let connection = hyper::server::conn::http1::Builder::new()
            .title_case_headers(true)
            .serve_connection(TokioIo::new(stream), TowerToHyperService::new(service));
        let connection = graceful.watch(connection);
        tokio::spawn(async move {
            if let Err(err) = connection.await {
                tracing::debug!(%peer, error = %err, "boot connection ended with an error");
            }
        });
    }
    drop(listener);
    tokio::select! {
        () = graceful.shutdown() => {}
        () = tokio::time::sleep(std::time::Duration::from_secs(5)) => {
            tracing::debug!("boot connections still open at shutdown; dropping them");
        }
    }
    Ok(())
}

/// Aggressive TCP keepalive on boot connections.
///
/// GRUB's TCP stack opens every boot from the same source port with the same
/// small initial sequence number, and never closes its connections. A
/// client that reboots therefore reuses the exact 4-tuple of a connection
/// the server still holds open, and its SYN is answered with an ACK for the
/// old connection instead of a SYN-ACK. Closing with FIN would not help:
/// TIME_WAIT rejects the repeated low sequence number. When keepalive gives
/// up, Linux resets the connection, freeing the 4-tuple within seconds.
fn boot_keepalive(stream: &mut tokio::net::TcpStream) {
    let keepalive = socket2::TcpKeepalive::new()
        .with_time(std::time::Duration::from_secs(3))
        .with_interval(std::time::Duration::from_secs(1))
        .with_retries(2);
    let sock = socket2::SockRef::from(&*stream);
    if let Err(err) = sock.set_tcp_keepalive(&keepalive) {
        tracing::debug!(error = %err, "cannot set keepalive on a boot connection");
    }
    // Keepalive only runs on an idle connection. GRUB hands over to the
    // kernel without acknowledging its last segments, which leaves the
    // server retransmitting, for up to 15 minutes by default. Six seconds
    // without any acknowledgement drops the connection instead; on a working
    // LAN an acknowledgement takes milliseconds.
    #[cfg(target_os = "linux")]
    if let Err(err) = sock.set_tcp_user_timeout(Some(std::time::Duration::from_secs(6))) {
        tracing::debug!(error = %err, "cannot set the user timeout on a boot connection");
    }
}

async fn bind(listener: &'static str, addr: SocketAddr) -> Result<TcpListener, StartupError> {
    TcpListener::bind(addr)
        .await
        .map_err(|source| StartupError::Bind {
            listener,
            addr,
            source,
        })
}

fn local_addr(listener: &'static str, l: &TcpListener) -> Result<SocketAddr, StartupError> {
    l.local_addr()
        .map_err(|source| StartupError::Serve { listener, source })
}

/// Resolves on Ctrl-C, or SIGTERM on Unix.
pub async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let term = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut s) => {
                s.recv().await;
            }
            Err(_) => std::future::pending::<()>().await,
        }
    };
    #[cfg(not(unix))]
    let term = std::future::pending::<()>();
    tokio::select! {
        () = ctrl_c => {},
        () = term => {},
    }
}
