//! `diskora-agent --config <agent.toml>`: report to the server and carry out
//! authorized reboot and shutdown requests. `--once` sends one heartbeat
//! and exits, for checking an installation.

use std::path::PathBuf;
use std::process::ExitCode;

use clap::Parser;
use diskora_agent::{Agent, AgentConfig, SystemExecutor};

#[derive(Debug, Parser)]
#[command(name = "diskora-agent", version, about = "Diskora client agent")]
struct Cli {
    #[arg(long, env = "DISKORA_AGENT_CONFIG", default_value = default_config())]
    config: PathBuf,
    /// Send one heartbeat, handle what it returns, and exit.
    #[arg(long)]
    once: bool,
}

const fn default_config() -> &'static str {
    if cfg!(windows) {
        r"C:\ProgramData\Diskora\agent.toml"
    } else {
        "/etc/diskora/agent.toml"
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();
    let cli = Cli::parse();
    let agent = match AgentConfig::load(&cli.config).and_then(|c| Agent::new(&c, SystemExecutor)) {
        Ok(agent) => agent,
        Err(err) => {
            eprintln!("error: {err}");
            return ExitCode::FAILURE;
        }
    };
    if cli.once {
        return match agent.tick().await {
            Ok(_) => {
                println!("heartbeat accepted");
                ExitCode::SUCCESS
            }
            Err(err) => {
                eprintln!("error: {err}");
                ExitCode::FAILURE
            }
        };
    }
    tracing::info!(report = ?agent.report(), "agent started");
    agent.run(stop_signal()).await;
    ExitCode::SUCCESS
}

/// Ctrl-C, or SIGTERM from the service manager on Unix.
async fn stop_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        if let Ok(mut term) = signal(SignalKind::terminate()) {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = term.recv() => {}
            }
            return;
        }
    }
    let _ = tokio::signal::ctrl_c().await;
}
