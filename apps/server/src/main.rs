use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, Subcommand};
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

    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Rebuild this server from a backup set, offline. The server must not
    /// be running, and catalog.path must not exist yet. Every file in the
    /// set is verified first; image versions are re-imported by a job when
    /// the server next starts.
    Restore {
        /// The set's `.manifest.json`.
        #[arg(long)]
        from: PathBuf,
    },
    /// Catalog schema and upgrade copies.
    Catalog {
        #[command(subcommand)]
        action: CatalogCommand,
    },
}

#[derive(Debug, Subcommand)]
enum CatalogCommand {
    /// The catalog's schema against this build, and its pre-migration copies.
    Status,
    /// Put a pre-migration copy back in place of the catalog, before
    /// installing an older Diskora. The service must be stopped. The catalog
    /// in place is moved aside, not deleted. Changes made since the upgrade
    /// are not in the copy.
    Rollback {
        /// A specific copy; by default the newest.
        #[arg(long)]
        to: Option<PathBuf>,
        /// Confirm: changes since the upgrade are left out of the catalog.
        #[arg(long)]
        yes: bool,
    },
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
    if let Some(Command::Restore { from }) = &args.command {
        if let Err(err) = config.validate() {
            tracing::error!("{err}");
            return ExitCode::FAILURE;
        }
        return match diskora_server::storage::backup::restore_offline(from, &config.catalog.path)
            .await
        {
            Ok(report) => {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&report).unwrap_or_default()
                );
                eprintln!(
                    "restored the catalog of backup {} ({}). Start diskora-server: job {} \
                     re-imports {} image versions. Client sessions, snapshots and game disks \
                     were not in the backup and start fresh.",
                    report.backup_id,
                    report.created_at,
                    report.restore_job,
                    report.versions_verified
                );
                ExitCode::SUCCESS
            }
            Err(err) => {
                tracing::error!("restore failed: {err}");
                ExitCode::FAILURE
            }
        };
    }
    if let Some(Command::Catalog { action }) = &args.command {
        return catalog_command(action, &config).await;
    }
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

async fn catalog_command(action: &CatalogCommand, config: &ServerConfig) -> ExitCode {
    use diskora_server::upgrade;
    let path = &config.catalog.path;
    let result = match action {
        CatalogCommand::Status => upgrade::status(path)
            .await
            .map(|s| serde_json::to_string_pretty(&s).unwrap_or_default()),
        CatalogCommand::Rollback { to, yes } => {
            if !yes {
                eprintln!(
                    "rollback replaces the catalog with its copy from before the last upgrade; \
                     changes made since then are left out. Stop diskora-server, then run again \
                     with --yes."
                );
                return ExitCode::from(2);
            }
            // A running server holds the catalog open and would keep writing
            // to the file that is moved aside.
            if tokio::time::timeout(
                std::time::Duration::from_secs(2),
                tokio::net::TcpStream::connect(config.admin.listen),
            )
            .await
            .is_ok_and(|c| c.is_ok())
            {
                eprintln!(
                    "something answers on the admin listener {}: stop diskora-server first",
                    config.admin.listen
                );
                return ExitCode::FAILURE;
            }
            upgrade::rollback(path, to.as_deref())
                .await
                .map(|r| serde_json::to_string_pretty(&r).unwrap_or_default())
        }
    };
    match result {
        Ok(text) => {
            println!("{text}");
            ExitCode::SUCCESS
        }
        Err(err) => {
            tracing::error!("{err}");
            ExitCode::FAILURE
        }
    }
}
