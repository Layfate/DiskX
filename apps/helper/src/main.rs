//! `diskora-helper`: the only Diskora process that runs as root.
//!
//! It accepts a closed set of typed requests on a local socket from allowed
//! peer UIDs, and acts only on Diskora-owned thin volumes in one approved pool
//! and Diskora-owned LIO exports on one approved portal. See
//! `diskora_storage::protocol` for the operations.

// Off Linux the helper only validates its configuration.
#![cfg_attr(not(unix), allow(dead_code))]

mod cmd;
mod config;
mod data;
mod error;
mod lio;
mod lvm;
mod paths;
mod service;
#[cfg(unix)]
mod socket;

use std::path::PathBuf;
use std::process::ExitCode;

use clap::Parser;
use tracing_subscriber::EnvFilter;

#[derive(Debug, Parser)]
#[command(version, about = "Diskora restricted storage helper")]
struct Args {
    #[arg(
        long,
        env = "DISKORA_HELPER_CONFIG",
        default_value = "/etc/diskora/helper.toml"
    )]
    config: PathBuf,
    /// Validate the configuration and probe LVM and configfs, then exit.
    #[arg(long)]
    check: bool,
}

#[tokio::main]
async fn main() -> ExitCode {
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_ansi(std::io::IsTerminal::is_terminal(&std::io::stderr()))
        .with_env_filter(
            EnvFilter::try_from_env("DISKORA_LOG").unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();
    let args = Args::parse();
    let config = match config::HelperConfig::load(&args.config) {
        Ok(c) => c,
        Err(err) => {
            tracing::error!("{err}");
            return ExitCode::FAILURE;
        }
    };
    let service = std::sync::Arc::new(service::Service::new(config));
    if let Err(err) = service.probe() {
        tracing::error!(error = %err, "storage backend probe failed");
        return ExitCode::FAILURE;
    }
    if args.check {
        println!(
            "{}: valid; volume group, thin pool and configfs reachable",
            args.config.display()
        );
        return ExitCode::SUCCESS;
    }
    run(service).await
}

#[cfg(unix)]
async fn run(service: std::sync::Arc<service::Service>) -> ExitCode {
    let shutdown = async {
        let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("signal handler");
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {},
            _ = term.recv() => {},
        }
    };
    match socket::serve(service, shutdown).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            tracing::error!(error = %err, "helper socket failed");
            ExitCode::FAILURE
        }
    }
}

#[cfg(not(unix))]
async fn run(_service: std::sync::Arc<service::Service>) -> ExitCode {
    tracing::error!("diskora-helper needs Linux (LVM and LIO)");
    ExitCode::FAILURE
}
