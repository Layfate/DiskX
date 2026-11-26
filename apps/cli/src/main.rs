//! `diskora` operator CLI. Talks to the loopback admin API; the token is read
//! from the configured token file and never taken from arguments.

use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, Subcommand};
use diskora_server::api::{ClientList, Readiness};
use diskora_server::auth::AdminToken;
use diskora_server::db::{Client, Profile};
use diskora_server::ServerConfig;
use serde::de::DeserializeOwned;
use uuid::Uuid;

#[derive(Debug, Parser)]
#[command(name = "diskora", version, about = "Diskora operator CLI")]
struct Cli {
    /// Path to the server configuration file.
    #[arg(
        long,
        global = true,
        env = "DISKORA_CONFIG",
        default_value = "/etc/diskora/diskora.toml"
    )]
    config: PathBuf,

    /// Print JSON instead of tables.
    #[arg(long, global = true)]
    json: bool,

    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Configuration commands.
    Config {
        #[command(subcommand)]
        command: ConfigCommand,
    },
    /// Show service readiness.
    Status,
    /// Client commands.
    Clients {
        #[command(subcommand)]
        command: ClientsCommand,
    },
    /// Boot-service commands.
    Boot {
        #[command(subcommand)]
        command: BootCommand,
    },
}

#[derive(Debug, Subcommand)]
enum BootCommand {
    /// Print the dnsmasq configuration for the boot segment (read-only
    /// preview; nothing is written or restarted).
    DnsmasqConfig,
}

#[derive(Debug, Subcommand)]
enum ConfigCommand {
    /// Parse and validate the configuration without starting anything.
    Check,
}

#[derive(Debug, Subcommand)]
enum ClientsCommand {
    /// List known clients.
    List,
    /// Enroll a discovered client.
    Enroll { id: Uuid },
    /// Assign a boot profile to an enrolled client.
    Assign {
        id: Uuid,
        #[arg(value_parser = parse_profile)]
        profile: Profile,
    },
}

fn parse_profile(s: &str) -> Result<Profile, String> {
    s.parse()
        .map_err(|()| format!("unknown profile {s:?}; available: linux-diagnostic"))
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    let cli = Cli::parse();
    match run(cli).await {
        Ok(code) => code,
        Err(message) => {
            eprintln!("error: {message}");
            ExitCode::FAILURE
        }
    }
}

async fn run(cli: Cli) -> Result<ExitCode, String> {
    if let Command::Config {
        command: ConfigCommand::Check,
    } = cli.command
    {
        return Ok(config_check(&cli.config));
    }
    if let Command::Boot {
        command: BootCommand::DnsmasqConfig,
    } = cli.command
    {
        let config = ServerConfig::load_validated(&cli.config).map_err(|e| e.to_string())?;
        let boot = config
            .enabled_boot()
            .map_err(|e| e.to_string())?
            .ok_or("boot.mode is \"disabled\"; there is no dnsmasq configuration to render")?;
        print!(
            "{}",
            diskora_server::dnsmasq::render(&boot, &cli.config.display().to_string())
        );
        return Ok(ExitCode::SUCCESS);
    }

    let config = ServerConfig::load_validated(&cli.config).map_err(|e| e.to_string())?;
    let api = Api::new(&config)?;

    match cli.command {
        Command::Config { .. } | Command::Boot { .. } => unreachable!("handled above"),
        Command::Status => {
            let (ok, readiness): (bool, Readiness) =
                api.get_allow_unavailable("/api/v1/health").await?;
            if cli.json {
                print_json(&readiness);
            } else {
                println!("status:  {}", readiness.status);
                println!("catalog: {}", readiness.catalog);
                println!(
                    "boot:    {} ({})",
                    readiness.boot,
                    config.boot.mode.as_str()
                );
                if let Some(detail) = &readiness.detail {
                    println!("detail:  {detail}");
                }
            }
            Ok(if ok {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            })
        }
        Command::Clients { command } => {
            match command {
                ClientsCommand::List => {
                    let list: ClientList =
                        api.send(api.http.get(api.url("/api/v1/clients"))).await?;
                    if cli.json {
                        print_json(&list);
                    } else {
                        print_clients(&list.clients);
                    }
                }
                ClientsCommand::Enroll { id } => {
                    let client: Client = api
                        .send(
                            api.http
                                .post(api.url(&format!("/api/v1/clients/{id}/enroll"))),
                        )
                        .await?;
                    print_client(&client, cli.json);
                }
                ClientsCommand::Assign { id, profile } => {
                    let client: Client = api
                        .send(
                            api.http
                                .put(api.url(&format!("/api/v1/clients/{id}/assignment")))
                                .json(&serde_json::json!({ "profile": profile })),
                        )
                        .await?;
                    print_client(&client, cli.json);
                }
            }
            Ok(ExitCode::SUCCESS)
        }
    }
}

fn config_check(path: &std::path::Path) -> ExitCode {
    match ServerConfig::load_validated(path) {
        Ok(config) => {
            println!(
                "{}: valid (boot mode: {})",
                path.display(),
                config.boot.mode.as_str()
            );
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("{}: invalid: {err}", path.display());
            ExitCode::FAILURE
        }
    }
}

struct Api {
    http: reqwest::Client,
    base: String,
    token: AdminToken,
}

impl Api {
    fn new(config: &ServerConfig) -> Result<Self, String> {
        let token = AdminToken::load(&config.admin.token_file).map_err(|e| e.to_string())?;
        let http = reqwest::Client::builder()
            .no_proxy()
            .timeout(std::time::Duration::from_secs(10))
            .build()
            .map_err(|e| e.to_string())?;
        Ok(Self {
            http,
            base: format!("http://{}", config.admin.listen),
            token,
        })
    }

    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.base)
    }

    async fn send<T: DeserializeOwned>(
        &self,
        request: reqwest::RequestBuilder,
    ) -> Result<T, String> {
        let response = request
            .bearer_auth(self.token.expose())
            .send()
            .await
            .map_err(|e| format!("cannot reach diskora-server at {}: {e}", self.base))?;
        let status = response.status();
        if status.is_success() {
            return response.json().await.map_err(|e| e.to_string());
        }
        Err(api_error(status, response).await)
    }

    /// Like `send` for GET, but a 503 still yields a body.
    async fn get_allow_unavailable<T: DeserializeOwned>(
        &self,
        path: &str,
    ) -> Result<(bool, T), String> {
        let response = self
            .http
            .get(self.url(path))
            .bearer_auth(self.token.expose())
            .send()
            .await
            .map_err(|e| format!("cannot reach diskora-server at {}: {e}", self.base))?;
        let status = response.status();
        if status.is_success() || status == reqwest::StatusCode::SERVICE_UNAVAILABLE {
            let body = response.json().await.map_err(|e| e.to_string())?;
            return Ok((status.is_success(), body));
        }
        Err(api_error(status, response).await)
    }
}

async fn api_error(status: reqwest::StatusCode, response: reqwest::Response) -> String {
    let body: serde_json::Value = response.json().await.unwrap_or_default();
    let code = body["error"]["code"].as_str().unwrap_or("unknown");
    let message = body["error"]["message"].as_str().unwrap_or("");
    format!("{status} {code}: {message}")
}

fn print_json<T: serde::Serialize>(value: &T) {
    println!(
        "{}",
        serde_json::to_string_pretty(value).expect("serializable")
    );
}

fn print_client(client: &Client, json: bool) {
    if json {
        print_json(client);
    } else {
        print_clients(std::slice::from_ref(client));
    }
}

fn print_clients(clients: &[Client]) {
    println!("{:<36}  {:<17}  {:<10}  PROFILE", "ID", "MAC", "STATE");
    for c in clients {
        let state = match c.state {
            diskora_server::db::ClientState::Discovered => "discovered",
            diskora_server::db::ClientState::Enrolled => "enrolled",
        };
        let profile = c.profile.map_or("-", Profile::as_str);
        println!(
            "{:<36}  {:<17}  {:<10}  {profile}",
            c.id,
            c.mac.to_string(),
            state
        );
    }
}
