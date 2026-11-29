//! A self-contained Diskora server for dashboard development and browser
//! end-to-end tests. NOT a product binary: storage is the in-memory backend,
//! everything binds to loopback, and the catalog lives in a temporary
//! directory that is removed on exit.
//!
//! ```text
//! cargo run -p diskora-server --example devserver -- --ui web/dist
//! ```
//!
//! On start it prints one JSON line: the admin URL, the bootstrap token, the
//! boot and agent URLs, and the dev control URL. The control listener stands
//! in for things a real lab does physically:
//!
//! - `POST /dev/initiator/{mac}/login` and `.../logout`: an iSCSI initiator
//!   logging in to or out of the client's current target.
//! - `POST /dev/source?name=<file>&bytes=<n>`: writes a RAW source file and
//!   returns its path, for image imports.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::routing::post;
use axum::{Json, Router};
use clap::Parser;
use diskora_server::server::BoundServer;
use diskora_server::storage::catalog::Catalog;
use diskora_server::ServerConfig;
use diskora_storage::fake::FakeStorage;
use serde::Deserialize;
use serde_json::json;

#[derive(Debug, Parser)]
struct Args {
    /// Built dashboard to serve at /ui/.
    #[arg(long)]
    ui: Option<PathBuf>,
    #[arg(long, default_value_t = 17480)]
    admin_port: u16,
    #[arg(long, default_value_t = 17481)]
    agent_port: u16,
    #[arg(long, default_value_t = 17482)]
    control_port: u16,
    #[arg(long, default_value_t = 18080)]
    boot_port: u16,
    /// Keep the catalog here instead of a temporary directory, so a
    /// restarted devserver finds it again. (The in-memory storage does not
    /// survive a restart.)
    #[arg(long)]
    state_dir: Option<PathBuf>,
}

const TOKEN: &str = "devserver-bootstrap-token-0123456789abcdef";

#[derive(Clone)]
struct Control {
    fake: Arc<FakeStorage>,
    store: diskora_server::db::ClientStore,
    sources: PathBuf,
}

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .with_writer(std::io::stderr)
        .init();
    let args = Args::parse();
    let temp = tempfile::tempdir().expect("temporary directory");
    let root = match &args.state_dir {
        Some(dir) => {
            std::fs::create_dir_all(dir).expect("state directory");
            dir.clone()
        }
        None => temp.path().to_path_buf(),
    };
    let token_file = root.join("admin.token");
    std::fs::write(&token_file, TOKEN).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&token_file, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    let sources = root.join("sources");
    std::fs::create_dir_all(&sources).unwrap();
    let catalog = root.join("catalog.db");
    let backups = root.join("backups");
    std::fs::create_dir_all(&backups).unwrap();
    let ui = args
        .ui
        .as_ref()
        .map(|p| std::fs::canonicalize(p).expect("--ui directory exists"))
        .map(|p| PathBuf::from(p.display().to_string().trim_start_matches(r"\\?\")));
    let toml = format!(
        r#"
[admin]
listen = "127.0.0.1:{admin}"
token_file = {token_file:?}
{ui}
allowed_origins = ["tauri://localhost", "http://tauri.localhost", "http://localhost:5173"]

[catalog]
path = {catalog:?}

[boot]
mode = "proxy"
interface = "lo"
subnet = "127.0.0.0/8"
boot_address = "127.0.0.1"
http_port = {boot}

[storage]
portal = "127.0.0.1:3260"
initiator_prefix = "iqn.2026-11.invalid.diskora"

[backup]
dir = {backups:?}

[alerts]
interval_seconds = 10

[agents]
listen = "127.0.0.1:{agent}"
heartbeat_seconds = 5
action_ttl_seconds = 600
allow_plaintext = true
"#,
        admin = args.admin_port,
        boot = args.boot_port,
        agent = args.agent_port,
        ui = ui
            .as_ref()
            .map(|p| format!("ui_dir = {:?}", p.display().to_string()))
            .unwrap_or_default(),
    );
    let config = ServerConfig::from_toml(&toml).expect("devserver config parses");
    let fake = Arc::new(FakeStorage::new());
    let server = BoundServer::bind_with_storage(&config, Some(fake.clone()))
        .await
        .expect("devserver binds");
    let store = diskora_server::db::ClientStore::open(&catalog)
        .await
        .unwrap();

    let control = Router::new()
        .route("/dev/initiator/{mac}/{action}", post(initiator))
        .route("/dev/source", post(source))
        .with_state(Control {
            fake,
            store,
            sources,
        });
    let control_addr: SocketAddr = ([127, 0, 0, 1], args.control_port).into();
    let listener = tokio::net::TcpListener::bind(control_addr).await.unwrap();
    tokio::spawn(async move { axum::serve(listener, control).await });

    println!(
        "{}",
        json!({
            "admin": format!("http://{}", server.admin_addr()),
            "ui": format!("http://{}/ui/", server.admin_addr()),
            "boot": server.boot_addr().map(|a| format!("http://{a}")),
            "agents": server.agents_addr().map(|a| format!("http://{a}")),
            "control": format!("http://{control_addr}"),
            "token": TOKEN,
        })
    );
    server
        .serve(diskora_server::server::shutdown_signal())
        .await
        .unwrap();
    drop(temp);
}

async fn initiator(
    State(c): State<Control>,
    Path((mac, action)): Path<(String, String)>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let logged_in = match action.as_str() {
        "login" => true,
        "logout" => false,
        _ => return Err((StatusCode::NOT_FOUND, "login or logout".into())),
    };
    let mac: diskora_server::MacAddress = mac
        .parse()
        .map_err(|_| (StatusCode::BAD_REQUEST, "bad mac".into()))?;
    let clients = c.store.list().await.map_err(internal)?;
    let client = clients
        .iter()
        .find(|x| x.mac == mac)
        .ok_or((StatusCode::NOT_FOUND, "no such client".into()))?;
    let session = Catalog::new(c.store.pool().clone())
        .live_session(client.id)
        .await
        .map_err(internal)?
        .ok_or((StatusCode::CONFLICT, "client has no storage session".into()))?;
    let target = session.target().map_err(internal)?;
    c.fake.set_logged_in(&target, logged_in);
    Ok(Json(
        json!({ "target": target.to_string(), "logged_in": logged_in }),
    ))
}

#[derive(Deserialize)]
struct SourceQuery {
    name: String,
    bytes: Option<usize>,
    fill: Option<u8>,
}

async fn source(
    State(c): State<Control>,
    Query(q): Query<SourceQuery>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    if !q
        .name
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
    {
        return Err((StatusCode::BAD_REQUEST, "plain file names only".into()));
    }
    let path = c.sources.join(&q.name);
    let bytes = vec![q.fill.unwrap_or(0x5a); q.bytes.unwrap_or(256 * 1024)];
    std::fs::write(&path, bytes).map_err(internal)?;
    Ok(Json(json!({ "path": path })))
}

fn internal(e: impl std::fmt::Display) -> (StatusCode, String) {
    (StatusCode::INTERNAL_SERVER_ERROR, e.to_string())
}
