use std::path::PathBuf;
use std::process::ExitCode;

use clap::Parser;
use diskora_server::server::{shutdown_signal, BoundServer};
use diskora_server::ServerConfig;
use tracing_subscriber::EnvFilter;

/// Diskora control-plane service.
#[derive(Debug, Parser)]
#[command(version)]
struct Args {
    /// Path to the server configuration file.
    #[arg(
        long,
        env = "DISKORA_CONFIG",
        default_value = "/etc/diskora/diskora.toml"
    )]
    config: PathBuf,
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
    let config = match ServerConfig::load(&args.config) {
        Ok(config) => config,
        Err(err) => {
            tracing::error!("{err}");
            return ExitCode::FAILURE;
        }
    };
    let server = match BoundServer::bind(&config).await {
        Ok(server) => server,
        Err(err) => {
            tracing::error!("{err}");
            return ExitCode::FAILURE;
        }
    };
    match server.serve(shutdown_signal()).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            tracing::error!("{err}");
            ExitCode::FAILURE
        }
    }
}
