//! `diskora` operator CLI. Talks to the loopback admin API; the token is read
//! from the configured token file and never taken from arguments.

use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use clap::{Args, Parser, Subcommand, ValueEnum};
use diskora_server::api::{
    ActionList, AgentCredential, AlertList, BackupList, ClientList, FleetList, IssuedOperator,
    OperatorList, Readiness,
};
use diskora_server::auth::AdminToken;
use diskora_server::db::{Client, Profile, Writeback};
use diskora_server::doctor::Status as DoctorStatus;
use diskora_server::fleet::Action;
use diskora_server::storage::api::{
    AuditList, ClientGames, ImageList, ImageView, JobList, OrphanList, SessionList, SessionView,
    SnapshotList, StorageStatus,
};
use diskora_server::storage::catalog::Session;
use diskora_server::storage::jobs::Job;
use diskora_server::ServerConfig;
use serde::de::DeserializeOwned;
use serde_json::{json, Value};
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

    /// Token file to authenticate with instead of the bootstrap token in
    /// admin.token_file (for example an operator token, mode 0600).
    #[arg(long, global = true, env = "DISKORA_TOKEN_FILE")]
    token_file: Option<PathBuf>,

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
    /// System and game images, their versions, updates and promotion.
    Images {
        #[command(subcommand)]
        command: ImagesCommand,
    },
    /// Game disks: which games a client gets, at which LUN.
    Games {
        #[command(subcommand)]
        command: GamesCommand,
    },
    /// Thin pool status, reconciliation and recovery.
    Storage {
        #[command(subcommand)]
        command: StorageCommand,
    },
    /// Durable jobs.
    Jobs {
        #[command(subcommand)]
        command: JobsCommand,
    },
    /// Run Diskora Doctor's read-only checks.
    Doctor {
        /// Also save a support bundle (no secrets) to this new file.
        #[arg(long)]
        bundle: Option<PathBuf>,
    },
    /// Operator accounts and their tokens (admin role).
    Operators {
        #[command(subcommand)]
        command: OperatorsCommand,
    },
    /// Agents and observed runtime of every client.
    Fleet,
    /// Health alerts raised by the periodic Doctor run.
    Alerts {
        #[command(subcommand)]
        command: AlertsCommand,
    },
    /// Backup sets of the catalog and image versions.
    Backups {
        #[command(subcommand)]
        command: BackupsCommand,
    },
    /// TLS certificates for the admin and agent listeners.
    Tls {
        #[command(subcommand)]
        command: TlsCommand,
    },
    /// The bootstrap token in admin.token_file.
    Token {
        #[command(subcommand)]
        command: TokenCommand,
    },
    /// Security-relevant actions, newest first.
    Audit {
        /// Only the trail of one request.
        #[arg(long)]
        correlation_id: Option<String>,
        #[arg(long, default_value_t = 50)]
        limit: u32,
    },
}

#[derive(Debug, Subcommand)]
enum AlertsCommand {
    /// Open alerts, or all with --all.
    List {
        #[arg(long)]
        all: bool,
    },
    /// Record that you have seen an alert.
    Ack { id: Uuid },
}

#[derive(Debug, Subcommand)]
enum BackupsCommand {
    /// Write a new backup set to backup.dir (admin).
    Create {
        #[command(flatten)]
        options: JobOptions,
    },
    List,
}

#[derive(Debug, Subcommand)]
enum OperatorsCommand {
    List,
    /// Create an operator. Its token is written to a new file (mode 0600)
    /// and never printed.
    Create {
        name: String,
        #[arg(long, value_enum)]
        role: RoleArg,
        /// When the token stops working, e.g. 2027-01-31T00:00:00Z.
        #[arg(long)]
        expires_at: Option<String>,
        #[arg(long)]
        token_out: PathBuf,
    },
    /// Replace an operator's token; the old one stops working at once.
    Rotate {
        id: Uuid,
        #[arg(long)]
        expires_at: Option<String>,
        #[arg(long)]
        token_out: PathBuf,
    },
    /// Revoke an operator for good.
    Revoke {
        id: Uuid,
    },
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum RoleArg {
    Viewer,
    Operator,
    Admin,
}

impl RoleArg {
    fn as_str(self) -> &'static str {
        match self {
            Self::Viewer => "viewer",
            Self::Operator => "operator",
            Self::Admin => "admin",
        }
    }
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum ActionArg {
    Reboot,
    Shutdown,
    Wake,
}

impl ActionArg {
    fn as_str(self) -> &'static str {
        match self {
            Self::Reboot => "reboot",
            Self::Shutdown => "shutdown",
            Self::Wake => "wake",
        }
    }
}

#[derive(Debug, Subcommand)]
enum BootCommand {
    /// Print the dnsmasq configuration for the boot segment (read-only
    /// preview; nothing is written or restarted).
    DnsmasqConfig,
    /// Print the static grub/grub.cfg for a Secure Boot segment, where
    /// clients start through a signed shim and GRUB (read-only preview).
    GrubConfig,
}

#[derive(Debug, Subcommand)]
enum TlsCommand {
    /// Write a new self-signed certificate and key (mode 0600). Refuses to
    /// overwrite either file.
    SelfSigned {
        #[arg(long)]
        cert: PathBuf,
        #[arg(long)]
        key: PathBuf,
        /// IP addresses or DNS names the certificate is for. 127.0.0.1 is
        /// always included so the local CLI can connect.
        #[arg(long = "san", required = true)]
        sans: Vec<String>,
        #[arg(long, default_value_t = 397)]
        days: u32,
    },
}

#[derive(Debug, Subcommand)]
enum TokenCommand {
    /// Replace the bootstrap token with a new random one, atomically. The
    /// server picks it up within seconds; the old token stops working.
    RotateBootstrap,
}

#[derive(Debug, Subcommand)]
enum ConfigCommand {
    /// Parse and validate the configuration without starting anything.
    Check,
}

/// Options for commands that start a job.
#[derive(Debug, Args)]
struct JobOptions {
    /// Return as soon as the job is recorded instead of waiting for it.
    #[arg(long)]
    no_wait: bool,
    /// Make a retried request return the original job instead of a new one.
    #[arg(long)]
    idempotency_key: Option<String>,
}

#[derive(Debug, Subcommand)]
enum ClientsCommand {
    /// List known clients.
    List,
    /// Issue (or replace) the agent credential of an enrolled client. The
    /// token is written to a new file (mode 0600) for the agent's host.
    AgentCredential {
        id: Uuid,
        #[arg(long)]
        out: PathBuf,
    },
    /// Remove a client's agent credential.
    RevokeAgent { id: Uuid },
    /// Ask for a fleet action: reboot or shutdown through the client's
    /// agent, or a Wake-on-LAN packet from the server.
    Action {
        id: Uuid,
        #[arg(value_enum)]
        kind: ActionArg,
    },
    /// A client's fleet actions, newest first.
    Actions { id: Uuid },
    /// Enroll a discovered client.
    Enroll { id: Uuid },
    /// Assign a boot profile to an enrolled client.
    Assign {
        id: Uuid,
        #[arg(value_parser = parse_profile)]
        profile: Profile,
        /// system-disk: the image to boot (name or id).
        #[arg(long)]
        image: Option<String>,
        /// system-disk: pin a version number instead of following the
        /// published one.
        #[arg(long)]
        version: Option<i64>,
        /// system-disk: what happens to the client's writes.
        #[arg(long, value_enum)]
        writeback: Option<WritebackArg>,
    },
    /// Show a client's storage session and who is logged in to it.
    Session { id: Uuid },
    /// Discard a client's private volume after a verified detach.
    Reset {
        id: Uuid,
        #[command(flatten)]
        job: JobOptions,
    },
    /// Take a crash-consistent snapshot of a client's private volume.
    Snapshot {
        id: Uuid,
        #[arg(long)]
        label: Option<String>,
        /// Exempt from retention.
        #[arg(long)]
        keep: bool,
        #[command(flatten)]
        job: JobOptions,
    },
    /// List a client's snapshots.
    Snapshots { id: Uuid },
    /// Delete one of a client's snapshots.
    DeleteSnapshot {
        id: Uuid,
        snapshot: Uuid,
        #[command(flatten)]
        job: JobOptions,
    },
    /// Replace a client's session with one made from a snapshot.
    Restore {
        id: Uuid,
        snapshot: Uuid,
        #[command(flatten)]
        job: JobOptions,
    },
    /// Turn a detached maintenance session into a new, validated image
    /// version (publish it separately).
    Promote {
        id: Uuid,
        #[arg(long)]
        note: Option<String>,
        #[command(flatten)]
        job: JobOptions,
    },
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum WritebackArg {
    Disposable,
    Persistent,
    Maintenance,
}

impl From<WritebackArg> for Writeback {
    fn from(w: WritebackArg) -> Self {
        match w {
            WritebackArg::Disposable => Self::Disposable,
            WritebackArg::Persistent => Self::Persistent,
            WritebackArg::Maintenance => Self::Maintenance,
        }
    }
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum FormatArg {
    Raw,
    Vhd,
    Vhdx,
    Wim,
}

impl FormatArg {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Raw => "raw",
            Self::Vhd => "vhd",
            Self::Vhdx => "vhdx",
            Self::Wim => "wim",
        }
    }
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum KindArg {
    /// An operating-system disk that boots.
    System,
    /// A shared game base, exported next to a system disk.
    Game,
}

#[derive(Debug, Subcommand)]
enum ImagesCommand {
    /// List images and their versions.
    List,
    /// Create an empty image.
    Create {
        name: String,
        #[arg(long, value_enum, default_value = "system")]
        kind: KindArg,
    },
    /// Show one image (name or id).
    Show { image: String },
    /// Import a source file (inside the helper's import directories) as a new
    /// validated version.
    Import {
        image: String,
        /// Absolute path on the server.
        path: PathBuf,
        #[arg(long, value_enum, default_value = "raw")]
        format: FormatArg,
        /// WIM: image index inside the file.
        #[arg(long)]
        wim_index: Option<u32>,
        /// WIM: size of the disk to create, in bytes (suffixes K, M, G, T).
        #[arg(long, value_parser = parse_size)]
        size: Option<u64>,
        #[arg(long)]
        os_build: Option<String>,
        #[arg(long)]
        driver_profile: Option<String>,
        #[arg(long)]
        note: Option<String>,
        #[command(flatten)]
        job: JobOptions,
    },
    /// Make a validated version the default for new sessions.
    Publish {
        image: String,
        version: i64,
        /// Scheduled promotion: publish at this time (e.g.
        /// 2026-12-01T03:00:00Z, or with a +08:00 offset). Returns at once.
        #[arg(long)]
        at: Option<String>,
        #[command(flatten)]
        job: JobOptions,
    },
    /// Point the image back at the version that was live before the current
    /// one (or at --version, which must have been published before).
    Rollback {
        image: String,
        #[arg(long)]
        version: Option<i64>,
        #[command(flatten)]
        job: JobOptions,
    },
    /// Stage an incremental update: a new validated version made from a RAW
    /// file of the same size, writing only the blocks that differ from the
    /// published version (or --from).
    Update {
        image: String,
        /// Absolute path on the server, inside the helper's import directories.
        path: PathBuf,
        #[arg(long)]
        from: Option<i64>,
        #[arg(long)]
        note: Option<String>,
        #[command(flatten)]
        job: JobOptions,
    },
    /// Retire an unreferenced version and remove its volume.
    Retire {
        image: String,
        version: i64,
        #[command(flatten)]
        job: JobOptions,
    },
    /// Copy a version's bytes to a new RAW file in an export directory.
    Export {
        image: String,
        version: i64,
        /// Absolute path on the server.
        path: PathBuf,
        #[command(flatten)]
        job: JobOptions,
    },
}

#[derive(Debug, Subcommand)]
enum GamesCommand {
    /// A client's game assignments and live game disks.
    List { client: Uuid },
    /// Give a client a game at a LUN (1-7; LUN 0 is the system disk).
    Assign {
        client: Uuid,
        game: String,
        #[arg(long)]
        lun: u8,
        #[arg(long, value_enum, default_value = "disposable")]
        writeback: WritebackArg,
        /// Pin a version number instead of following the published one.
        #[arg(long)]
        version: Option<i64>,
    },
    /// Remove a game assignment. A disposable game disk goes at the next
    /// boot; a persistent one waits for a reset.
    Unassign { client: Uuid, game: String },
    /// Discard a client's disk of one game (the client must be logged out).
    Reset {
        client: Uuid,
        game: String,
        #[command(flatten)]
        job: JobOptions,
    },
    /// Turn a detached maintenance game disk into a new, validated version.
    Promote {
        client: Uuid,
        game: String,
        #[arg(long)]
        note: Option<String>,
        #[command(flatten)]
        job: JobOptions,
    },
    /// Recover an `unknown` game disk.
    Recover {
        disk: Uuid,
        #[arg(value_enum)]
        action: RecoverArg,
    },
}

#[derive(Debug, Subcommand)]
enum StorageCommand {
    /// Thin pool usage and admission thresholds.
    Status,
    /// List live storage sessions.
    Sessions,
    /// Compare the catalog with the helper and settle what it can.
    Reconcile,
    /// Helper volumes the catalog does not account for.
    Orphans,
    /// BootStorm admission, boot preparation latency, pool and cache.
    Metrics,
    /// The optional writethrough read cache in front of the thin pool.
    Cache {
        #[command(subcommand)]
        command: CacheCommand,
    },
    /// Recover an `unknown` session.
    Recover {
        session: Uuid,
        #[arg(value_enum)]
        action: RecoverArg,
    },
}

#[derive(Debug, Subcommand)]
enum CacheCommand {
    Status,
    /// Put the helper's cache_volume in front of the pool's data (writethrough).
    Attach {
        #[command(flatten)]
        job: JobOptions,
    },
    /// Take the cache out of the I/O path; its volume is kept.
    Detach {
        #[command(flatten)]
        job: JobOptions,
    },
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum RecoverArg {
    /// Record the UUID of the volume carrying the session's name.
    Adopt,
    /// Mark the session removed without touching the backend.
    Forget,
}

#[derive(Debug, Subcommand)]
enum JobsCommand {
    /// Newest first.
    List {
        #[arg(long, default_value_t = 20)]
        limit: u32,
    },
    Show {
        id: Uuid,
    },
    /// Wait until a job finishes.
    Wait {
        id: Uuid,
    },
    /// Cancel a queued job, or ask a running one to stop.
    Cancel {
        id: Uuid,
    },
}

fn parse_profile(s: &str) -> Result<Profile, String> {
    s.parse()
        .map_err(|()| format!("unknown profile {s:?}; available: linux-diagnostic, system-disk"))
}

fn parse_size(s: &str) -> Result<u64, String> {
    let s = s.trim();
    let (digits, shift) = match s.char_indices().last() {
        Some((i, c)) if c.is_ascii_alphabetic() => {
            let shift = match c.to_ascii_uppercase() {
                'K' => 10,
                'M' => 20,
                'G' => 30,
                'T' => 40,
                _ => return Err(format!("unknown size suffix in {s:?}")),
            };
            (&s[..i], shift)
        }
        _ => (s, 0),
    };
    let n: u64 = digits.parse().map_err(|_| format!("{s:?} is not a size"))?;
    n.checked_mul(1 << shift)
        .ok_or_else(|| format!("{s:?} is too large"))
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
    if let Command::Tls {
        command:
            TlsCommand::SelfSigned {
                cert,
                key,
                sans,
                days,
            },
    } = &cli.command
    {
        return tls_self_signed(cert, key, sans, *days);
    }
    if let Command::Token {
        command: TokenCommand::RotateBootstrap,
    } = cli.command
    {
        let config = ServerConfig::load_validated(&cli.config).map_err(|e| e.to_string())?;
        let path = &config.admin.token_file;
        diskora_server::auth::write_token_file(path, &diskora_server::auth::generate_token())
            .map_err(|e| format!("cannot write {}: {e}", path.display()))?;
        println!(
            "bootstrap token in {} replaced; diskora-server uses it within seconds",
            path.display()
        );
        return Ok(ExitCode::SUCCESS);
    }
    if let Command::Boot {
        command: BootCommand::GrubConfig,
    } = cli.command
    {
        let config = ServerConfig::load_validated(&cli.config).map_err(|e| e.to_string())?;
        let boot = config
            .enabled_boot()
            .map_err(|e| e.to_string())?
            .ok_or("boot.mode is \"disabled\"; there is no GRUB configuration to render")?;
        print!("{}", diskora_server::boot::grub_cfg(&boot));
        return Ok(ExitCode::SUCCESS);
    }
    if let Command::Boot {
        command: BootCommand::DnsmasqConfig,
    } = cli.command
    {
        let config = ServerConfig::load_validated(&cli.config).map_err(|e| e.to_string())?;
        let segments = config.enabled_segments().map_err(|e| e.to_string())?;
        if segments.is_empty() {
            return Err(
                "boot.mode is \"disabled\"; there is no dnsmasq configuration to render".into(),
            );
        }
        print!(
            "{}",
            diskora_server::dnsmasq::render_segments(&segments, &cli.config.display().to_string())
        );
        return Ok(ExitCode::SUCCESS);
    }

    let config = ServerConfig::load_validated(&cli.config).map_err(|e| e.to_string())?;
    let api = Api::new(&config, cli.token_file.as_deref())?;
    let json = cli.json;

    match cli.command {
        Command::Config { .. }
        | Command::Boot { .. }
        | Command::Tls { .. }
        | Command::Token { .. } => unreachable!("handled above"),
        Command::Status => {
            let (ok, readiness): (bool, Readiness) =
                api.get_allow_unavailable("/api/v1/health").await?;
            if json {
                print_json(&readiness);
            } else {
                println!("status:  {}", readiness.status);
                println!("catalog: {}", readiness.catalog);
                println!(
                    "boot:    {} ({})",
                    readiness.boot,
                    config.boot.mode.as_str()
                );
                println!("storage: {}", readiness.storage);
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
        Command::Clients { command } => clients(&api, command, json).await,
        Command::Images { command } => images(&api, command, json).await,
        Command::Games { command } => games(&api, command, json).await,
        Command::Storage { command } => storage(&api, command, json).await,
        Command::Jobs { command } => jobs(&api, command, json).await,
        Command::Doctor { bundle } => doctor(&api, bundle, json).await,
        Command::Alerts { command } => match command {
            AlertsCommand::List { all } => {
                let list: AlertList = api
                    .get(if all {
                        "/api/v1/alerts?all=true"
                    } else {
                        "/api/v1/alerts"
                    })
                    .await?;
                if json {
                    print_json(&list);
                } else if list.alerts.is_empty() {
                    println!("no alerts");
                } else {
                    for a in &list.alerts {
                        println!(
                            "{}  {:<4}  {:<22}  {:<10}  {}{}",
                            a.id,
                            a.severity,
                            a.key,
                            if a.resolved_at.is_some() {
                                "resolved"
                            } else if a.acknowledged_by.is_some() {
                                "acked"
                            } else {
                                "open"
                            },
                            a.summary,
                            a.remedy
                                .as_deref()
                                .map(|r| format!(" -> {r}"))
                                .unwrap_or_default()
                        );
                    }
                }
                Ok(ExitCode::SUCCESS)
            }
            AlertsCommand::Ack { id } => {
                let alert: diskora_server::alerts::Alert = api
                    .send(api.http.post(api.url(&format!("/api/v1/alerts/{id}/ack"))))
                    .await?;
                if json {
                    print_json(&alert);
                } else {
                    println!("alert {} acknowledged", alert.key);
                }
                Ok(ExitCode::SUCCESS)
            }
        },
        Command::Backups { command } => match command {
            BackupsCommand::Create { options } => {
                api.job("/api/v1/backups", None, &options, json).await
            }
            BackupsCommand::List => {
                let list: BackupList = api.get("/api/v1/backups").await?;
                if json {
                    print_json(&list);
                } else {
                    println!(
                        "directory: {}",
                        list.dir.as_deref().unwrap_or("(no [backup] configured)")
                    );
                    for b in &list.backups {
                        println!(
                            "{}  {}  {} versions  {} bytes  {}",
                            b.created_at, b.prefix, b.versions, b.bytes, b.id
                        );
                    }
                }
                Ok(ExitCode::SUCCESS)
            }
        },
        Command::Operators { command } => operators(&api, command, json).await,
        Command::Fleet => {
            let list: FleetList = api.get("/api/v1/fleet").await?;
            if json {
                print_json(&list);
            } else {
                println!(
                    "{:<17}  {:<8}  {:<7}  {:<16}  {:<10}  LAST SEEN",
                    "MAC", "ENROLLED", "ONLINE", "HOSTNAME", "OS"
                );
                for e in &list.clients {
                    let rt = e.runtime.as_ref();
                    println!(
                        "{:<17}  {:<8}  {:<7}  {:<16}  {:<10}  {}",
                        e.mac.to_string(),
                        e.enrolled,
                        if e.agent_credential_issued_at.is_none() {
                            "no agent".to_owned()
                        } else {
                            e.online.to_string()
                        },
                        rt.map_or("-", |r| r.hostname.as_str()),
                        rt.map_or("-", |r| r.os.as_str()),
                        rt.map_or("-", |r| r.last_seen_at.as_str()),
                    );
                }
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::Audit {
            correlation_id,
            limit,
        } => {
            let mut path = format!("/api/v1/audit?limit={limit}");
            if let Some(c) = &correlation_id {
                path.push_str(&format!("&correlation_id={}", query_escape(c)));
            }
            let list: AuditList = api.get(&path).await?;
            if json {
                print_json(&list);
            } else {
                for e in &list.entries {
                    println!(
                        "{}  {:<14}  {:<20}  {:<9}  {}  {}",
                        e.at,
                        e.actor,
                        e.action,
                        e.outcome,
                        e.resource,
                        e.detail.as_deref().unwrap_or("")
                    );
                }
            }
            Ok(ExitCode::SUCCESS)
        }
    }
}

fn tls_self_signed(
    cert: &std::path::Path,
    key: &std::path::Path,
    sans: &[String],
    days: u32,
) -> Result<ExitCode, String> {
    if !(1..=3650).contains(&days) {
        return Err("--days must be 1 to 3650".into());
    }
    for path in [cert, key] {
        if path.exists() {
            return Err(format!("{} already exists", path.display()));
        }
    }
    let mut all: Vec<String> = sans.to_vec();
    if !all.iter().any(|s| s == "127.0.0.1") {
        all.push("127.0.0.1".into());
    }
    let (cert_pem, key_pem) = diskora_server::tls::self_signed(&all, days)?;
    write_secret(key, key_pem.trim_end())?;
    std::fs::write(cert, cert_pem).map_err(|e| format!("cannot write {}: {e}", cert.display()))?;
    println!(
        "self-signed certificate for {} (valid {days} days) written to {} and {}",
        all.join(", "),
        cert.display(),
        key.display()
    );
    Ok(ExitCode::SUCCESS)
}

/// Writes a secret to a new file that only its owner can read. Refuses to
/// overwrite.
fn write_secret(path: &std::path::Path, secret: &str) -> Result<(), String> {
    use std::io::Write;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .open(path)
        .map_err(|e| format!("cannot create {}: {e}", path.display()))?;
    file.write_all(format!("{secret}\n").as_bytes())
        .and_then(|()| file.sync_all())
        .map_err(|e| format!("cannot write {}: {e}", path.display()))
}

async fn doctor(api: &Api, bundle: Option<PathBuf>, json: bool) -> Result<ExitCode, String> {
    let report: diskora_server::doctor::Report = api.get("/api/v1/doctor").await?;
    if json {
        print_json(&report);
    } else {
        println!("diskora-server {}: {:?}", report.version, report.status);
        for c in &report.checks {
            let mark = match c.status {
                DoctorStatus::Ok => "ok  ",
                DoctorStatus::Skip => "skip",
                DoctorStatus::Warn => "WARN",
                DoctorStatus::Fail => "FAIL",
            };
            println!("[{mark}] {:<22} {}", c.id, c.summary);
            if let Some(remedy) = &c.remedy {
                println!("       {:<22} -> {remedy}", "");
            }
        }
    }
    if let Some(path) = bundle {
        let value: Value = api.get("/api/v1/doctor/bundle").await?;
        let text = serde_json::to_string_pretty(&value).map_err(|e| e.to_string())?;
        write_secret(&path, &text)?;
        if !json {
            eprintln!("support bundle written to {}", path.display());
        }
    }
    Ok(match report.status {
        DoctorStatus::Fail => ExitCode::FAILURE,
        _ => ExitCode::SUCCESS,
    })
}

async fn operators(api: &Api, command: OperatorsCommand, json: bool) -> Result<ExitCode, String> {
    match command {
        OperatorsCommand::List => {
            let list: OperatorList = api.get("/api/v1/operators").await?;
            if json {
                print_json(&list);
            } else {
                println!(
                    "{:<36}  {:<20}  {:<8}  {:<24}  STATE",
                    "ID", "NAME", "ROLE", "EXPIRES"
                );
                for o in &list.operators {
                    println!(
                        "{:<36}  {:<20}  {:<8}  {:<24}  {}",
                        o.id,
                        o.name,
                        o.role,
                        o.expires_at.as_deref().unwrap_or("never"),
                        if o.revoked_at.is_some() {
                            "revoked"
                        } else {
                            "active"
                        }
                    );
                }
            }
        }
        OperatorsCommand::Create {
            name,
            role,
            expires_at,
            token_out,
        } => {
            if token_out.exists() {
                return Err(format!("{} already exists", token_out.display()));
            }
            let issued: IssuedOperator = api
                .send(api.http.post(api.url("/api/v1/operators")).json(&json!({
                    "name": name, "role": role.as_str(), "expires_at": expires_at,
                })))
                .await?;
            write_secret(&token_out, &issued.token)?;
            if json {
                print_json(&issued.operator);
            } else {
                println!(
                    "operator {} ({}) created; token written to {}",
                    issued.operator.name,
                    issued.operator.role,
                    token_out.display()
                );
            }
        }
        OperatorsCommand::Rotate {
            id,
            expires_at,
            token_out,
        } => {
            if token_out.exists() {
                return Err(format!("{} already exists", token_out.display()));
            }
            let issued: IssuedOperator = api
                .send(
                    api.http
                        .post(api.url(&format!("/api/v1/operators/{id}/rotate")))
                        .json(&json!({ "expires_at": expires_at })),
                )
                .await?;
            write_secret(&token_out, &issued.token)?;
            if json {
                print_json(&issued.operator);
            } else {
                println!(
                    "token of {} rotated; new token written to {}",
                    issued.operator.name,
                    token_out.display()
                );
            }
        }
        OperatorsCommand::Revoke { id } => {
            let operator: diskora_server::access::Operator = api
                .send(
                    api.http
                        .post(api.url(&format!("/api/v1/operators/{id}/revoke"))),
                )
                .await?;
            if json {
                print_json(&operator);
            } else {
                println!("operator {} revoked", operator.name);
            }
        }
    }
    Ok(ExitCode::SUCCESS)
}

fn print_actions(actions: &[Action]) {
    println!(
        "{:<36}  {:<8}  {:<9}  {:<14}  {:<24}  DETAIL",
        "ID", "KIND", "STATE", "BY", "CREATED"
    );
    for a in actions {
        println!(
            "{:<36}  {:<8}  {:<9}  {:<14}  {:<24}  {}",
            a.id,
            a.kind.as_str(),
            a.state,
            a.requested_by,
            a.created_at,
            a.detail.as_deref().unwrap_or("")
        );
    }
}

async fn clients(api: &Api, command: ClientsCommand, json: bool) -> Result<ExitCode, String> {
    match command {
        ClientsCommand::AgentCredential { id, out } => {
            if out.exists() {
                return Err(format!("{} already exists", out.display()));
            }
            let credential: AgentCredential = api
                .send(
                    api.http
                        .post(api.url(&format!("/api/v1/clients/{id}/agent-credential"))),
                )
                .await?;
            write_secret(&out, &credential.token)?;
            if !json {
                println!(
                    "agent credential for {id} written to {}; any earlier credential stopped working",
                    out.display()
                );
            }
        }
        ClientsCommand::RevokeAgent { id } => {
            api.send_empty(
                api.http
                    .delete(api.url(&format!("/api/v1/clients/{id}/agent-credential"))),
            )
            .await?;
            if !json {
                println!("agent credential of {id} revoked");
            }
        }
        ClientsCommand::Action { id, kind } => {
            let action: Action = api
                .send(
                    api.http
                        .post(api.url(&format!("/api/v1/clients/{id}/actions")))
                        .json(&json!({ "kind": kind.as_str() })),
                )
                .await?;
            if json {
                print_json(&action);
            } else {
                print_actions(std::slice::from_ref(&action));
            }
        }
        ClientsCommand::Actions { id } => {
            let list: ActionList = api.get(&format!("/api/v1/clients/{id}/actions")).await?;
            if json {
                print_json(&list);
            } else {
                print_actions(&list.actions);
            }
        }
        ClientsCommand::List => {
            let list: ClientList = api.get("/api/v1/clients").await?;
            if json {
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
            print_client(&client, json);
        }
        ClientsCommand::Assign {
            id,
            profile,
            image,
            version,
            writeback,
        } => {
            let mut body = json!({ "profile": profile });
            if let Some(image) = image {
                body["image"] = json!(image);
            }
            if let Some(version) = version {
                body["version"] = json!(version);
            }
            if let Some(writeback) = writeback {
                body["writeback"] = json!(Writeback::from(writeback));
            }
            let client: Client = api
                .send(
                    api.http
                        .put(api.url(&format!("/api/v1/clients/{id}/assignment")))
                        .json(&body),
                )
                .await?;
            print_client(&client, json);
        }
        ClientsCommand::Session { id } => {
            let view: SessionView = api.get(&format!("/api/v1/clients/{id}/session")).await?;
            if json {
                print_json(&view);
            } else {
                match &view.session {
                    None => println!("no live session"),
                    Some(s) => {
                        print_sessions(std::slice::from_ref(s));
                        match &view.logged_in {
                            Some(list) if list.is_empty() => println!("logged in: nobody"),
                            Some(list) => println!("logged in: {}", list.join(", ")),
                            None => println!("logged in: unknown (helper unavailable)"),
                        }
                    }
                }
            }
        }
        ClientsCommand::Reset { id, job } => {
            return api
                .job(&format!("/api/v1/clients/{id}/reset"), None, &job, json)
                .await
        }
        ClientsCommand::Snapshot {
            id,
            label,
            keep,
            job,
        } => {
            let body = json!({ "label": label, "keep": keep });
            return api
                .job(
                    &format!("/api/v1/clients/{id}/snapshots"),
                    Some(body),
                    &job,
                    json,
                )
                .await;
        }
        ClientsCommand::Snapshots { id } => {
            let list: SnapshotList = api.get(&format!("/api/v1/clients/{id}/snapshots")).await?;
            if json {
                print_json(&list);
            } else {
                println!(
                    "{:<36}  {:<8}  {:<4}  {:<24}  LABEL",
                    "ID", "STATE", "KEEP", "CREATED"
                );
                for s in &list.snapshots {
                    println!(
                        "{:<36}  {:<8}  {:<4}  {:<24}  {}",
                        s.id,
                        s.state.as_str(),
                        if s.keep { "yes" } else { "no" },
                        s.created_at,
                        s.label.as_deref().unwrap_or("")
                    );
                }
            }
        }
        ClientsCommand::DeleteSnapshot { id, snapshot, job } => {
            return api
                .job_with(
                    api.http
                        .delete(api.url(&format!("/api/v1/clients/{id}/snapshots/{snapshot}"))),
                    &job,
                    json,
                )
                .await
        }
        ClientsCommand::Restore { id, snapshot, job } => {
            return api
                .job(
                    &format!("/api/v1/clients/{id}/restore"),
                    Some(json!({ "snapshot": snapshot })),
                    &job,
                    json,
                )
                .await
        }
        ClientsCommand::Promote { id, note, job } => {
            return api
                .job(
                    &format!("/api/v1/clients/{id}/promote"),
                    Some(json!({ "note": note })),
                    &job,
                    json,
                )
                .await
        }
    }
    Ok(ExitCode::SUCCESS)
}

fn print_games(view: &ClientGames, json: bool) {
    if json {
        print_json(view);
        return;
    }
    if view.games.is_empty() {
        println!("no games assigned");
    } else {
        println!("{:<4}  {:<24}  {:<11}  PIN", "LUN", "GAME", "WRITEBACK");
        for g in &view.games {
            println!(
                "{:<4}  {:<24}  {:<11}  {}",
                g.assignment.lun,
                g.image_name,
                g.assignment.writeback.as_str(),
                g.version.map_or("-".to_owned(), |v| format!("v{v}"))
            );
        }
    }
    if !view.disks.is_empty() {
        println!();
        println!(
            "{:<36}  {:<11}  {:<12}  {:<5}  VOLUME",
            "GAME DISK", "WRITEBACK", "STATE", "BOOTS"
        );
        for d in &view.disks {
            println!(
                "{:<36}  {:<11}  {:<12}  {:<5}  {}",
                d.id,
                d.writeback.as_str(),
                d.state.as_str(),
                d.boot_count,
                d.volume_name
            );
        }
    }
}

async fn games(api: &Api, command: GamesCommand, json: bool) -> Result<ExitCode, String> {
    let game_path =
        |client: Uuid, game: &str| format!("/api/v1/clients/{client}/games/{}", path_escape(game));
    match command {
        GamesCommand::List { client } => {
            let view: ClientGames = api.get(&format!("/api/v1/clients/{client}/games")).await?;
            print_games(&view, json);
        }
        GamesCommand::Assign {
            client,
            game,
            lun,
            writeback,
            version,
        } => {
            let mut body = json!({ "lun": lun, "writeback": Writeback::from(writeback) });
            if let Some(v) = version {
                body["version"] = json!(v);
            }
            let view: ClientGames = api
                .send(api.http.put(api.url(&game_path(client, &game))).json(&body))
                .await?;
            print_games(&view, json);
        }
        GamesCommand::Unassign { client, game } => {
            let view: ClientGames = api
                .send(api.http.delete(api.url(&game_path(client, &game))))
                .await?;
            print_games(&view, json);
        }
        GamesCommand::Reset { client, game, job } => {
            return api
                .job(
                    &format!("{}/reset", game_path(client, &game)),
                    None,
                    &job,
                    json,
                )
                .await
        }
        GamesCommand::Promote {
            client,
            game,
            note,
            job,
        } => {
            return api
                .job(
                    &format!("{}/promote", game_path(client, &game)),
                    Some(json!({ "note": note })),
                    &job,
                    json,
                )
                .await
        }
        GamesCommand::Recover { disk, action } => {
            let action = match action {
                RecoverArg::Adopt => "adopt",
                RecoverArg::Forget => "forget",
            };
            let disk: Value = api
                .send(
                    api.http
                        .post(api.url(&format!("/api/v1/game-disks/{disk}/recover")))
                        .json(&json!({ "action": action })),
                )
                .await?;
            if json {
                print_json(&disk);
            } else {
                println!(
                    "game disk {}: {}",
                    disk["id"].as_str().unwrap_or("?"),
                    disk["state"].as_str().unwrap_or("?")
                );
            }
        }
    }
    Ok(ExitCode::SUCCESS)
}

async fn images(api: &Api, command: ImagesCommand, json: bool) -> Result<ExitCode, String> {
    match command {
        ImagesCommand::List => {
            let list: ImageList = api.get("/api/v1/images").await?;
            if json {
                print_json(&list);
            } else {
                println!(
                    "{:<36}  {:<24}  {:<6}  {:<9}  VERSIONS",
                    "ID", "NAME", "KIND", "PUBLISHED"
                );
                for i in &list.images {
                    println!(
                        "{:<36}  {:<24}  {:<6}  {:<9}  {}",
                        i.image.id,
                        i.image.name,
                        i.image.kind.as_str(),
                        i.published_version
                            .map_or("-".to_owned(), |n| n.to_string()),
                        i.versions.len()
                    );
                }
            }
        }
        ImagesCommand::Create { name, kind } => {
            let kind = match kind {
                KindArg::System => "system",
                KindArg::Game => "game",
            };
            let view: ImageView = api
                .send(
                    api.http
                        .post(api.url("/api/v1/images"))
                        .json(&json!({ "name": name, "kind": kind })),
                )
                .await?;
            print_image(&view, json);
        }
        ImagesCommand::Show { image } => {
            let view: ImageView = api
                .get(&format!("/api/v1/images/{}", path_escape(&image)))
                .await?;
            print_image(&view, json);
        }
        ImagesCommand::Import {
            image,
            path,
            format,
            wim_index,
            size,
            os_build,
            driver_profile,
            note,
            job,
        } => {
            let mut body = json!({ "image": image, "path": path, "format": format.as_str() });
            for (key, value) in [
                ("os_build", os_build),
                ("driver_profile", driver_profile),
                ("note", note),
            ] {
                if let Some(v) = value {
                    body[key] = json!(v);
                }
            }
            if let Some(i) = wim_index {
                body["wim_index"] = json!(i);
            }
            if let Some(s) = size {
                body["size_bytes"] = json!(s);
            }
            return api
                .job("/api/v1/images/import", Some(body), &job, json)
                .await;
        }
        ImagesCommand::Publish {
            image,
            version,
            at,
            job,
        } => {
            let mut body = json!({ "version": version });
            // A scheduled job finishes later; do not wait for it here.
            let job = JobOptions {
                no_wait: job.no_wait || at.is_some(),
                idempotency_key: job.idempotency_key,
            };
            if let Some(at) = at {
                body["at"] = json!(at);
            }
            return api
                .job(
                    &format!("/api/v1/images/{}/publish", path_escape(&image)),
                    Some(body),
                    &job,
                    json,
                )
                .await;
        }
        ImagesCommand::Rollback {
            image,
            version,
            job,
        } => {
            let body = version.map(|v| json!({ "version": v }));
            return api
                .job(
                    &format!("/api/v1/images/{}/rollback", path_escape(&image)),
                    body,
                    &job,
                    json,
                )
                .await;
        }
        ImagesCommand::Update {
            image,
            path,
            from,
            note,
            job,
        } => {
            let mut body = json!({ "path": path });
            if let Some(from) = from {
                body["from_version"] = json!(from);
            }
            if let Some(note) = note {
                body["note"] = json!(note);
            }
            return api
                .job(
                    &format!("/api/v1/images/{}/update", path_escape(&image)),
                    Some(body),
                    &job,
                    json,
                )
                .await;
        }
        ImagesCommand::Retire {
            image,
            version,
            job,
        } => {
            return api
                .job(
                    &format!(
                        "/api/v1/images/{}/versions/{version}/retire",
                        path_escape(&image)
                    ),
                    None,
                    &job,
                    json,
                )
                .await
        }
        ImagesCommand::Export {
            image,
            version,
            path,
            job,
        } => {
            return api
                .job(
                    &format!(
                        "/api/v1/images/{}/versions/{version}/export",
                        path_escape(&image)
                    ),
                    Some(json!({ "path": path })),
                    &job,
                    json,
                )
                .await
        }
    }
    Ok(ExitCode::SUCCESS)
}

async fn storage(api: &Api, command: StorageCommand, json: bool) -> Result<ExitCode, String> {
    match command {
        StorageCommand::Status => {
            let s: StorageStatus = api.get("/api/v1/storage").await?;
            if json {
                print_json(&s);
            } else {
                println!(
                    "pool:      {}/{} ({} bytes)",
                    s.pool.volume_group, s.pool.thin_pool, s.pool.size_bytes
                );
                println!(
                    "data:      {:.1}% (new allocations stop at {}%)",
                    s.pool.data_percent, s.max_data_percent
                );
                println!(
                    "metadata:  {:.1}% (new allocations stop at {}%)",
                    s.pool.metadata_percent, s.max_metadata_percent
                );
                println!("admitting: {}", if s.admitting { "yes" } else { "no" });
                println!("portal:    {}", s.portal);
            }
        }
        StorageCommand::Sessions => {
            let list: SessionList = api.get("/api/v1/sessions").await?;
            if json {
                print_json(&list);
            } else {
                print_sessions(&list.sessions);
            }
        }
        StorageCommand::Reconcile => {
            let report: Value = api
                .send(api.http.post(api.url("/api/v1/storage/reconcile")))
                .await?;
            print_json(&report);
            let unknown = report["sessions_unknown"]
                .as_array()
                .is_some_and(|a| !a.is_empty());
            return Ok(if unknown {
                ExitCode::FAILURE
            } else {
                ExitCode::SUCCESS
            });
        }
        StorageCommand::Orphans => {
            let list: OrphanList = api.get("/api/v1/storage/orphans").await?;
            if json {
                print_json(&list);
            } else if list.volumes.is_empty() {
                println!("no orphan volumes");
            } else {
                println!("{:<40}  {:<40}  SIZE", "NAME", "UUID");
                for v in &list.volumes {
                    println!("{:<40}  {:<40}  {}", v.name.as_str(), v.uuid, v.size_bytes);
                }
            }
        }
        StorageCommand::Metrics => {
            let m: Value = api.get("/api/v1/storage/metrics").await?;
            if json {
                print_json(&m);
            } else {
                let b = &m["bootstorm"];
                println!(
                    "booting:   {} of {} (window {}s), {} waiting",
                    b["booting"],
                    b["max_booting"],
                    b["boot_window_seconds"],
                    b["waiting"].as_array().map_or(0, Vec::len)
                );
                println!(
                    "admitted:  {}, deferred {}, expired waiters {}",
                    b["admitted_total"], b["deferred_total"], b["expired_waiters_total"]
                );
                println!("wait ms:   {}", percentiles(&b["wait_ms"]));
                println!("prepare:   {}", percentiles(&m["prepare_ms"]));
                println!("sessions:  {}", m["live_sessions"]);
                if let Some(p) = m["pool"].as_object() {
                    println!(
                        "pool:      {:.1}% data, {:.1}% metadata",
                        p["data_percent"].as_f64().unwrap_or(0.0),
                        p["metadata_percent"].as_f64().unwrap_or(0.0)
                    );
                }
                print_cache(&m["cache"]);
            }
        }
        StorageCommand::Cache { command } => match command {
            CacheCommand::Status => {
                let c: Value = api.get("/api/v1/storage/cache").await?;
                if json {
                    print_json(&c);
                } else {
                    print_cache(&c);
                }
            }
            CacheCommand::Attach { job } => {
                return api
                    .job("/api/v1/storage/cache/attach", None, &job, json)
                    .await
            }
            CacheCommand::Detach { job } => {
                return api
                    .job("/api/v1/storage/cache/detach", None, &job, json)
                    .await
            }
        },
        StorageCommand::Recover { session, action } => {
            let action = match action {
                RecoverArg::Adopt => "adopt",
                RecoverArg::Forget => "forget",
            };
            let s: Session = api
                .send(
                    api.http
                        .post(api.url(&format!("/api/v1/sessions/{session}/recover")))
                        .json(&json!({ "action": action })),
                )
                .await?;
            if json {
                print_json(&s);
            } else {
                print_sessions(std::slice::from_ref(&s));
            }
        }
    }
    Ok(ExitCode::SUCCESS)
}

async fn jobs(api: &Api, command: JobsCommand, json: bool) -> Result<ExitCode, String> {
    let job = match command {
        JobsCommand::List { limit } => {
            let list: JobList = api.get(&format!("/api/v1/jobs?limit={limit}")).await?;
            if json {
                print_json(&list);
            } else {
                println!(
                    "{:<36}  {:<16}  {:<9}  {:<24}  ERROR",
                    "ID", "KIND", "STATE", "CREATED"
                );
                for j in &list.jobs {
                    println!(
                        "{:<36}  {:<16}  {:<9}  {:<24}  {}",
                        j.id,
                        j.kind,
                        j.state.as_str(),
                        j.created_at,
                        j.error_code.as_deref().unwrap_or("")
                    );
                }
            }
            return Ok(ExitCode::SUCCESS);
        }
        JobsCommand::Show { id } => api.get(&format!("/api/v1/jobs/{id}")).await?,
        JobsCommand::Wait { id } => api.wait(id).await?,
        JobsCommand::Cancel { id } => {
            api.send(api.http.post(api.url(&format!("/api/v1/jobs/{id}/cancel"))))
                .await?
        }
    };
    print_job(&job, json);
    Ok(job_exit(&job))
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

/// Percent-escapes everything but unreserved characters.
fn query_escape(s: &str) -> String {
    s.bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
                char::from(b).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}

fn path_escape(s: &str) -> String {
    query_escape(s)
}

struct Api {
    http: reqwest::Client,
    base: String,
    token: AdminToken,
}

/// Longest the server holds a job request open (`?wait=`).
const WAIT_SECONDS: u64 = 30;

impl Api {
    fn new(config: &ServerConfig, token_file: Option<&std::path::Path>) -> Result<Self, String> {
        let token = AdminToken::load(token_file.unwrap_or(&config.admin.token_file))
            .map_err(|e| e.to_string())?;
        let mut builder = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(10));
        // An unspecified listen address is reached on loopback.
        let mut addr = config.admin.listen;
        if addr.ip().is_unspecified() {
            addr.set_ip(std::net::Ipv4Addr::LOCALHOST.into());
        }
        let scheme = match &config.admin.tls {
            None => "http",
            Some(tls) => {
                // Trust exactly the server's own certificate (or the CA in
                // that file), not the system store.
                let pem = std::fs::read(&tls.cert_file)
                    .map_err(|e| format!("cannot read {}: {e}", tls.cert_file.display()))?;
                for cert in
                    reqwest::Certificate::from_pem_bundle(&pem).map_err(|e| e.to_string())?
                {
                    builder = builder.add_root_certificate(cert);
                }
                builder = builder.tls_built_in_root_certs(false).https_only(true);
                "https"
            }
        };
        let http = builder.build().map_err(|e| e.to_string())?;
        Ok(Self {
            http,
            base: format!("{scheme}://{addr}"),
            token,
        })
    }

    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.base)
    }

    async fn get<T: DeserializeOwned>(&self, path: &str) -> Result<T, String> {
        self.send(self.http.get(self.url(path))).await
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

    /// Like `send`, for responses without a body.
    async fn send_empty(&self, request: reqwest::RequestBuilder) -> Result<(), String> {
        let response = request
            .bearer_auth(self.token.expose())
            .send()
            .await
            .map_err(|e| format!("cannot reach diskora-server at {}: {e}", self.base))?;
        let status = response.status();
        if status.is_success() {
            return Ok(());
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

    /// POSTs a job request.
    async fn job(
        &self,
        path: &str,
        body: Option<Value>,
        options: &JobOptions,
        json: bool,
    ) -> Result<ExitCode, String> {
        let mut request = self.http.post(self.url(path));
        if let Some(body) = body {
            request = request.json(&body);
        }
        self.job_with(request, options, json).await
    }

    async fn job_with(
        &self,
        mut request: reqwest::RequestBuilder,
        options: &JobOptions,
        json: bool,
    ) -> Result<ExitCode, String> {
        if let Some(key) = &options.idempotency_key {
            request = request.header("idempotency-key", key);
        }
        let job: Job = self.send(request).await?;
        if options.no_wait {
            print_job(&job, json);
            return Ok(ExitCode::SUCCESS);
        }
        if !json {
            eprintln!("job {} ({}) queued", job.id, job.kind);
        }
        let job = self.wait(job.id).await?;
        print_job(&job, json);
        Ok(job_exit(&job))
    }

    async fn wait(&self, id: Uuid) -> Result<Job, String> {
        let mut last = (-1, -1);
        loop {
            let job: Job = self
                .send(
                    self.http
                        .get(self.url(&format!("/api/v1/jobs/{id}?wait={WAIT_SECONDS}")))
                        .timeout(Duration::from_secs(WAIT_SECONDS + 15)),
                )
                .await?;
            if job.state.is_terminal() {
                return Ok(job);
            }
            let now = (job.progress_done, job.progress_total);
            if now != last && job.progress_total > 0 {
                eprintln!(
                    "job {}: {} ({:.0}%)",
                    job.id,
                    job.state.as_str(),
                    job.progress_done as f64 * 100.0 / job.progress_total as f64
                );
                last = now;
            }
        }
    }
}

fn percentiles(p: &Value) -> String {
    let ms = |k: &str| p[k].as_u64().map_or("-".to_owned(), |v| v.to_string());
    format!(
        "p50 {} p95 {} p99 {} max {} (n={})",
        ms("p50"),
        ms("p95"),
        ms("p99"),
        ms("max"),
        p["count"]
    )
}

fn print_cache(c: &Value) {
    if !c.is_object() {
        println!("cache:     unknown (helper unavailable)");
    } else if c["configured"] != true {
        println!("cache:     not configured");
    } else if c["attached"] != true {
        println!(
            "cache:     {} configured, detached",
            c["cache_volume"].as_str().unwrap_or("?")
        );
    } else {
        println!(
            "cache:     {} attached ({}), {}/{} blocks used, read hit ratio {}",
            c["cache_volume"].as_str().unwrap_or("?"),
            c["mode"].as_str().unwrap_or("?"),
            c["used_blocks"],
            c["total_blocks"],
            c["read_hit_ratio"]
                .as_f64()
                .map_or("-".to_owned(), |r| format!("{:.1}%", r * 100.0))
        );
    }
}

fn job_exit(job: &Job) -> ExitCode {
    use diskora_server::storage::jobs::JobState;
    match job.state {
        JobState::Succeeded | JobState::Queued | JobState::Running => ExitCode::SUCCESS,
        JobState::Failed | JobState::Cancelled => ExitCode::FAILURE,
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

fn print_job(job: &Job, json: bool) {
    if json {
        print_json(job);
        return;
    }
    println!("job:      {}", job.id);
    println!("kind:     {}", job.kind);
    println!("state:    {}", job.state.as_str());
    if let Some(at) = &job.not_before {
        println!("not before: {at}");
    }
    if let (Some(code), message) = (&job.error_code, &job.error_message) {
        println!("error:    {code}: {}", message.as_deref().unwrap_or(""));
    }
    if let Some(result) = &job.result {
        println!("result:   {result}");
    }
}

fn print_image(view: &ImageView, json: bool) {
    if json {
        print_json(view);
        return;
    }
    println!(
        "image:     {} ({}, {})",
        view.image.name,
        view.image.kind.as_str(),
        view.image.id
    );
    println!(
        "published: {}",
        view.published_version
            .map_or("-".to_owned(), |n| format!("v{n}"))
    );
    if view.versions.is_empty() {
        return;
    }
    println!(
        "{:<4}  {:<10}  {:<11}  {:<14}  {:<16}  BLAKE3",
        "VER", "STATE", "SOURCE", "SIZE", "OS BUILD"
    );
    for v in &view.versions {
        println!(
            "{:<4}  {:<10}  {:<11}  {:<14}  {:<16}  {}",
            v.number,
            v.state.as_str(),
            v.source_format.as_str(),
            v.virtual_size.map_or("-".to_owned(), |s| s.to_string()),
            v.os_build.as_deref().unwrap_or("-"),
            v.blake3.as_deref().map_or("-", |b| &b[..16])
        );
    }
    if !view.publications.is_empty() {
        println!();
        println!("{:<24}  {:<8}  {:<8}  ACTOR", "WHEN", "ACTION", "VERSION");
        for p in &view.publications {
            let number = view
                .versions
                .iter()
                .find(|v| v.id == p.version_id)
                .map_or("?".to_owned(), |v| format!("v{}", v.number));
            println!("{:<24}  {:<8}  {:<8}  {}", p.at, p.action, number, p.actor);
        }
    }
}

fn print_sessions(sessions: &[Session]) {
    println!(
        "{:<36}  {:<36}  {:<11}  {:<12}  {:<5}  TARGET",
        "SESSION", "CLIENT", "WRITEBACK", "STATE", "BOOTS"
    );
    for s in sessions {
        println!(
            "{:<36}  {:<36}  {:<11}  {:<12}  {:<5}  {}",
            s.id,
            s.client_id,
            s.writeback.as_str(),
            s.state.as_str(),
            s.boot_count,
            s.target_iqn.as_deref().unwrap_or("-")
        );
        if let Some(detail) = &s.detail {
            println!("  detail: {detail}");
        }
    }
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
        let profile = match (c.profile, c.writeback) {
            (None, _) => "-".to_owned(),
            (Some(Profile::SystemDisk), Some(w)) => format!("system-disk ({w})"),
            (Some(p), _) => p.as_str().to_owned(),
        };
        println!(
            "{:<36}  {:<17}  {:<10}  {profile}",
            c.id,
            c.mac.to_string(),
            state
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes() {
        assert_eq!(parse_size("4096"), Ok(4096));
        assert_eq!(parse_size("64G"), Ok(64 << 30));
        assert_eq!(parse_size("2t"), Ok(2 << 40));
        assert!(parse_size("1X").is_err());
        assert!(parse_size("G").is_err());
        assert!(parse_size("99999999999T").is_err());
    }

    #[test]
    fn escapes() {
        assert_eq!(query_escape("win11.v2_a-b"), "win11.v2_a-b");
        assert_eq!(query_escape("a b/c&d"), "a%20b%2Fc%26d");
    }
}
