//! Startup: validate, open the catalog, bind listeners, serve until shutdown.

use std::future::{Future, IntoFuture};
use std::net::SocketAddr;
use std::sync::Arc;

use tokio::net::TcpListener;
use tokio::sync::watch;

use crate::api::{admin_router, AdminState, BootReadiness};
use crate::auth::{AdminToken, TokenError};
use crate::boot::{boot_router, BootService};
use crate::config::{ConfigError, ServerConfig};
use crate::db::{ClientStore, StoreError};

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
}

/// A server whose listeners are bound but not yet serving.
pub struct BoundServer {
    store: ClientStore,
    admin: (TcpListener, axum::Router),
    boot: Option<(TcpListener, axum::Router)>,
    admin_addr: SocketAddr,
    boot_addr: Option<SocketAddr>,
}

impl BoundServer {
    /// Validates `config` before touching the network, then binds.
    pub async fn bind(config: &ServerConfig) -> Result<Self, StartupError> {
        config.validate()?;
        let enabled = config.enabled_boot()?;
        let token = AdminToken::load(&config.admin.token_file)?;
        if let Some(parent) = config.catalog.path.parent() {
            if !parent.as_os_str().is_empty() && !parent.exists() {
                return Err(StartupError::CatalogDir(parent.to_path_buf()));
            }
        }
        let store = ClientStore::open(&config.catalog.path).await?;

        let (readiness, boot_service) = match &enabled {
            None => (BootReadiness::Disabled, None),
            Some(_) => match BootService::from_config(store.clone(), config) {
                Ok(service) => (BootReadiness::Ready, Some(Arc::new(service))),
                Err(err) => {
                    tracing::error!(error = %err, "boot configuration failed; boot listener not started");
                    (BootReadiness::Unavailable(err.to_string()), None)
                }
            },
        };

        let admin_router = admin_router(AdminState {
            store: store.clone(),
            token: Arc::new(token),
            boot: Arc::new(readiness),
        });
        let admin_listener = bind("admin", config.admin.listen).await?;
        let admin_addr = local_addr("admin", &admin_listener)?;

        let boot = match (enabled, boot_service) {
            (Some(net), Some(service)) => {
                let listener = bind("boot", net.listen_addr()).await?;
                tracing::info!(
                    mode = net.mode.as_str(),
                    interface = %net.interface,
                    "boot listener enabled"
                );
                Some((listener, boot_router(service)))
            }
            _ => None,
        };
        let boot_addr = boot
            .as_ref()
            .map(|(l, _)| local_addr("boot", l))
            .transpose()?;

        Ok(Self {
            store,
            admin: (admin_listener, admin_router),
            boot,
            admin_addr,
            boot_addr,
        })
    }

    pub fn admin_addr(&self) -> SocketAddr {
        self.admin_addr
    }

    pub fn boot_addr(&self) -> Option<SocketAddr> {
        self.boot_addr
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
        let admin = tokio::spawn(
            axum::serve(admin_listener, admin_router)
                .with_graceful_shutdown(wait(rx.clone()))
                .into_future(),
        );
        let boot = self.boot.map(|(listener, router)| {
            tokio::spawn(
                axum::serve(
                    listener,
                    router.into_make_service_with_connect_info::<SocketAddr>(),
                )
                .with_graceful_shutdown(wait(rx.clone()))
                .into_future(),
            )
        });

        shutdown.await;
        tracing::info!("shutting down");
        let _ = tx.send(true);

        let admin_result = admin.await.expect("admin task panicked");
        let boot_result = match boot {
            Some(task) => task.await.expect("boot task panicked"),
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
        Ok(())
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
