//! Diskora client agent.
//!
//! Runs on a client OS (Windows or Linux), holds a credential for exactly
//! one enrolled client, and talks only to the server's agent listener. Each
//! heartbeat reports what the agent observes and collects the actions an
//! operator queued: `reboot` or `shutdown`. The agent never accepts inbound
//! connections and runs nothing else.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub mod system;

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentConfig {
    /// The server's agent listener, e.g. `http://192.0.2.10:7481`.
    pub server: String,
    /// File holding this client's agent token.
    pub token_file: PathBuf,
    /// Carry out reboot and shutdown. When false, they are reported as
    /// failed with "execution disabled" (useful for a first rollout).
    #[serde(default = "yes")]
    pub execute: bool,
    /// For an `https://` server: the PEM certificate (or CA) to trust. The
    /// agent trusts nothing else; there is no system store fallback.
    #[serde(default)]
    pub ca_file: Option<PathBuf>,
}

fn yes() -> bool {
    true
}

#[derive(Debug, thiserror::Error)]
pub enum AgentError {
    #[error("cannot read {path}: {source}")]
    Read {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("invalid configuration: {0}")]
    Config(String),
    #[error("agent token in {0} is malformed")]
    Token(PathBuf),
    #[error("server: {0}")]
    Http(String),
}

impl AgentConfig {
    pub fn load(path: &Path) -> Result<Self, AgentError> {
        let text = std::fs::read_to_string(path).map_err(|source| AgentError::Read {
            path: path.to_path_buf(),
            source,
        })?;
        let config: Self = toml::from_str(&text).map_err(|e| AgentError::Config(e.to_string()))?;
        if !(config.server.starts_with("http://") || config.server.starts_with("https://")) {
            return Err(AgentError::Config(
                "server must start with http:// or https://".into(),
            ));
        }
        if config.server.starts_with("https://") && config.ca_file.is_none() {
            return Err(AgentError::Config(
                "an https:// server needs ca_file: the certificate to trust".into(),
            ));
        }
        Ok(config)
    }

    pub fn token(&self) -> Result<String, AgentError> {
        let raw = std::fs::read_to_string(&self.token_file).map_err(|source| AgentError::Read {
            path: self.token_file.clone(),
            source,
        })?;
        let token = raw.trim().to_owned();
        let ok = token
            .strip_prefix("dska_")
            .is_some_and(|r| r.len() == 64 && r.bytes().all(|b| b.is_ascii_hexdigit()));
        if !ok {
            return Err(AgentError::Token(self.token_file.clone()));
        }
        Ok(token)
    }
}

/// What the agent reports. Mirrors the server's `fleet::Report`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Report {
    pub hostname: String,
    pub os: String,
    pub os_version: String,
    pub agent_version: String,
    pub uptime_seconds: u64,
    pub system_disk: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Action {
    pub id: Uuid,
    pub kind: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct HeartbeatReply {
    pub client_id: Uuid,
    pub heartbeat_seconds: u32,
    pub actions: Vec<Action>,
}

/// Carries out power actions. Tests substitute a recorder.
pub trait Executor: Send + Sync {
    /// Starts `kind` (`reboot` or `shutdown`) and returns once it is
    /// scheduled, leaving time to report the outcome.
    fn start(&self, kind: &str) -> Result<String, String>;
}

/// The real thing: the platform's own shutdown command, with a short delay.
pub struct SystemExecutor;

impl Executor for SystemExecutor {
    fn start(&self, kind: &str) -> Result<String, String> {
        system::power(kind)
    }
}

pub struct Agent<E: Executor> {
    http: reqwest::Client,
    server: String,
    token: String,
    execute: bool,
    executor: E,
    started: Instant,
    boot_uptime: u64,
    facts: system::Facts,
}

impl<E: Executor> Agent<E> {
    pub fn new(config: &AgentConfig, executor: E) -> Result<Self, AgentError> {
        let mut builder = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(15));
        if let Some(ca) = &config.ca_file {
            let pem = std::fs::read(ca).map_err(|source| AgentError::Read {
                path: ca.clone(),
                source,
            })?;
            let certs = reqwest::Certificate::from_pem_bundle(&pem)
                .map_err(|e| AgentError::Config(format!("{}: {e}", ca.display())))?;
            for cert in certs {
                builder = builder.add_root_certificate(cert);
            }
            builder = builder.tls_built_in_root_certs(false);
        }
        let http = builder
            .build()
            .map_err(|e| AgentError::Http(e.to_string()))?;
        Ok(Self {
            http,
            server: config.server.trim_end_matches('/').to_owned(),
            token: config.token()?,
            execute: config.execute,
            executor,
            started: Instant::now(),
            boot_uptime: system::uptime_seconds().unwrap_or(0),
            facts: system::Facts::collect(),
        })
    }

    pub fn report(&self) -> Report {
        Report {
            hostname: self.facts.hostname.clone(),
            os: self.facts.os.clone(),
            os_version: self.facts.os_version.clone(),
            agent_version: env!("CARGO_PKG_VERSION").to_owned(),
            uptime_seconds: self.boot_uptime + self.started.elapsed().as_secs(),
            system_disk: self.facts.system_disk.clone(),
        }
    }

    async fn post<T: serde::de::DeserializeOwned>(
        &self,
        path: &str,
        body: &impl Serialize,
    ) -> Result<T, AgentError> {
        let response = self
            .http
            .post(format!("{}{path}", self.server))
            .bearer_auth(&self.token)
            .json(body)
            .send()
            .await
            .map_err(|e| AgentError::Http(e.to_string()))?;
        let status = response.status();
        if !status.is_success() {
            let text = response.text().await.unwrap_or_default();
            return Err(AgentError::Http(format!("{status}: {text}")));
        }
        response
            .json()
            .await
            .map_err(|e| AgentError::Http(e.to_string()))
    }

    /// One heartbeat, then each delivered action in order. Returns the
    /// interval the server asked for.
    pub async fn tick(&self) -> Result<Duration, AgentError> {
        let reply: HeartbeatReply = self.post("/agent/v1/heartbeat", &self.report()).await?;
        for action in &reply.actions {
            let (outcome, detail) = if !matches!(action.kind.as_str(), "reboot" | "shutdown") {
                (
                    "failed",
                    format!("this agent does not carry out {:?}", action.kind),
                )
            } else if !self.execute {
                ("failed", "execution disabled in agent.toml".to_owned())
            } else {
                match self.executor.start(&action.kind) {
                    Ok(detail) => ("succeeded", detail),
                    Err(detail) => ("failed", detail),
                }
            };
            tracing::info!(action = %action.id, kind = %action.kind, outcome, %detail, "action handled");
            let _: serde_json::Value = self
                .post(
                    &format!("/agent/v1/actions/{}/result", action.id),
                    &serde_json::json!({ "outcome": outcome, "detail": detail }),
                )
                .await?;
        }
        Ok(Duration::from_secs(u64::from(
            reply.heartbeat_seconds.max(5),
        )))
    }

    /// Runs until `stop` resolves. Failures back off up to five minutes.
    pub async fn run(&self, stop: impl std::future::Future<Output = ()>) {
        tokio::pin!(stop);
        let mut backoff = Duration::from_secs(5);
        loop {
            let wait = match self.tick().await {
                Ok(interval) => {
                    backoff = Duration::from_secs(5);
                    interval
                }
                Err(err) => {
                    tracing::warn!(error = %err, retry_in = ?backoff, "heartbeat failed");
                    let wait = backoff;
                    backoff = (backoff * 2).min(Duration::from_secs(300));
                    wait
                }
            };
            tokio::select! {
                () = &mut stop => return,
                () = tokio::time::sleep(wait) => {}
            }
        }
    }
}
