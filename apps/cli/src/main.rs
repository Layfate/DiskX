//! `diskora` operator CLI. Talks to the loopback admin API; the token is read
//! from the configured token file and never taken from arguments.

use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use clap::{Args, Parser, Subcommand, ValueEnum};
use diskora_server::api::{ClientList, Readiness};
use diskora_server::auth::AdminToken;
use diskora_server::db::{Client, Profile, Writeback};
use diskora_server::storage::api::{
    AuditList, ImageList, ImageView, JobList, OrphanList, SessionList, SessionView, SnapshotList,
    StorageStatus,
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
    /// System-disk images and their versions.
    Images {
        #[command(subcommand)]
        command: ImagesCommand,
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

#[derive(Debug, Subcommand)]
enum ImagesCommand {
    /// List images and their versions.
    List,
    /// Create an empty image.
    Create { name: String },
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
    let json = cli.json;

    match cli.command {
        Command::Config { .. } | Command::Boot { .. } => unreachable!("handled above"),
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
        Command::Storage { command } => storage(&api, command, json).await,
        Command::Jobs { command } => jobs(&api, command, json).await,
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

async fn clients(api: &Api, command: ClientsCommand, json: bool) -> Result<ExitCode, String> {
    match command {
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

async fn images(api: &Api, command: ImagesCommand, json: bool) -> Result<ExitCode, String> {
    match command {
        ImagesCommand::List => {
            let list: ImageList = api.get("/api/v1/images").await?;
            if json {
                print_json(&list);
            } else {
                println!("{:<36}  {:<24}  {:<9}  VERSIONS", "ID", "NAME", "PUBLISHED");
                for i in &list.images {
                    println!(
                        "{:<36}  {:<24}  {:<9}  {}",
                        i.image.id,
                        i.image.name,
                        i.published_version
                            .map_or("-".to_owned(), |n| n.to_string()),
                        i.versions.len()
                    );
                }
            }
        }
        ImagesCommand::Create { name } => {
            let view: ImageView = api
                .send(
                    api.http
                        .post(api.url("/api/v1/images"))
                        .json(&json!({ "name": name })),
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
            job,
        } => {
            return api
                .job(
                    &format!("/api/v1/images/{}/publish", path_escape(&image)),
                    Some(json!({ "version": version })),
                    &job,
                    json,
                )
                .await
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
    fn new(config: &ServerConfig) -> Result<Self, String> {
        let token = AdminToken::load(&config.admin.token_file).map_err(|e| e.to_string())?;
        let http = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(10))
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
    println!("image:     {} ({})", view.image.name, view.image.id);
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
