//! Typed server configuration and its validation rules.
//!
//! Boot services default to `disabled`. Enabling them is an explicit operator
//! decision, and dedicated DHCP needs a second, separate opt-in.

use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::path::{Path, PathBuf};

use diskora_storage::IqnPrefix;
use ipnet::Ipv4Net;
use serde::Deserialize;

pub const DEFAULT_ADMIN_LISTEN: &str = "127.0.0.1:7480";
pub const DEFAULT_BOOT_HTTP_PORT: u16 = 8080;
/// The name of the `[boot]` segment.
pub const PRIMARY_SEGMENT: &str = "primary";
/// Linux `IFNAMSIZ` minus the trailing NUL.
const MAX_INTERFACE_LEN: usize = 15;

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServerConfig {
    #[serde(default)]
    pub admin: AdminConfig,
    pub catalog: CatalogConfig,
    #[serde(default)]
    pub boot: BootConfig,
    #[serde(default)]
    pub profiles: ProfilesConfig,
    /// System-disk storage through `diskora-helper`. Absent: storage
    /// endpoints answer `503 storage_disabled` and no system-disk client
    /// boots.
    pub storage: Option<StorageConfig>,
    /// Optional client agents. Absent: no agent listener.
    pub agents: Option<AgentsConfig>,
    /// Backup sets (catalog and image versions). Needs `[storage]`.
    pub backup: Option<BackupConfig>,
    #[serde(default)]
    pub alerts: AlertsConfig,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BackupConfig {
    /// Where backup sets are written. Must be in the helper's
    /// `export_dirs` (and, on the server you restore to, `import_dirs`), and
    /// writable by the server's user.
    pub dir: PathBuf,
    /// Doctor warns when the newest backup is older than this.
    #[serde(default = "default_backup_max_age")]
    pub max_age_hours: u32,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AlertsConfig {
    /// How often Doctor runs to open and resolve alerts.
    #[serde(default = "default_alert_interval")]
    pub interval_seconds: u32,
    /// Notifications are POSTed here as JSON.
    #[serde(default)]
    pub webhook_url: Option<String>,
    /// Trust only this certificate or CA for an https webhook.
    #[serde(default)]
    pub webhook_ca_file: Option<PathBuf>,
}

impl Default for AlertsConfig {
    fn default() -> Self {
        Self {
            interval_seconds: default_alert_interval(),
            webhook_url: None,
            webhook_ca_file: None,
        }
    }
}

/// The listener client agents report to.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentsConfig {
    pub listen: SocketAddr,
    #[serde(default = "default_heartbeat_seconds")]
    pub heartbeat_seconds: u32,
    /// An action nobody collects within this time expires.
    #[serde(default = "default_action_ttl_seconds")]
    pub action_ttl_seconds: u32,
    /// Without `tls`, agent tokens cross the network in clear text. Must
    /// then be set to `true`, on an isolated management segment only.
    #[serde(default)]
    pub allow_plaintext: bool,
    #[serde(default)]
    pub tls: Option<TlsConfig>,
}

/// A PEM certificate chain and its private key (mode 0600). Both are
/// re-read when they change.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TlsConfig {
    pub cert_file: PathBuf,
    pub key_file: PathBuf,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StorageConfig {
    #[serde(default = "default_helper_socket")]
    pub helper_socket: PathBuf,
    /// The iSCSI portal clients log in to. Must match the helper's `portal`.
    pub portal: SocketAddrV4,
    /// Prefix of the initiator names Diskora gives clients:
    /// `<prefix>:client-<mac>`.
    pub initiator_prefix: IqnPrefix,
    /// New allocations (sessions, imports, snapshots) are refused once the
    /// thin pool's data or metadata usage reaches these percentages.
    #[serde(default = "default_max_data_percent")]
    pub max_data_percent: f64,
    #[serde(default = "default_max_metadata_percent")]
    pub max_metadata_percent: f64,
    /// Snapshots kept per client, not counting ones marked `keep`.
    #[serde(default = "default_snapshot_retention")]
    pub snapshot_retention: u32,
    /// Jobs that run at the same time (each on a different resource).
    #[serde(default = "default_job_workers")]
    pub job_workers: usize,
    /// Boot admission when many clients start at once.
    #[serde(default)]
    pub bootstorm: crate::storage::bootstorm::BootstormConfig,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AdminConfig {
    #[serde(default = "default_admin_listen")]
    pub listen: SocketAddr,
    #[serde(default = "default_token_file")]
    pub token_file: PathBuf,
    /// Built web dashboard (`web/dist`), served at `/ui/` when set.
    #[serde(default)]
    pub ui_dir: Option<PathBuf>,
    /// Browser origins allowed to call the API cross-origin, such as the
    /// desktop app's `tauri://localhost` and `http://tauri.localhost`.
    #[serde(default)]
    pub allowed_origins: Vec<String>,
    /// HTTPS for the admin listener. Required to listen anywhere but
    /// loopback.
    #[serde(default)]
    pub tls: Option<TlsConfig>,
}

impl Default for AdminConfig {
    fn default() -> Self {
        Self {
            listen: default_admin_listen(),
            token_file: default_token_file(),
            ui_dir: None,
            allowed_origins: Vec::new(),
            tls: None,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CatalogConfig {
    pub path: PathBuf,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BootMode {
    #[default]
    Disabled,
    Proxy,
    Dedicated,
}

impl BootMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Disabled => "disabled",
            Self::Proxy => "proxy",
            Self::Dedicated => "dedicated",
        }
    }

    pub fn is_enabled(self) -> bool {
        self != Self::Disabled
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BootConfig {
    #[serde(default)]
    pub mode: BootMode,
    pub interface: Option<String>,
    pub subnet: Option<Ipv4Net>,
    pub boot_address: Option<Ipv4Addr>,
    pub gateway: Option<Ipv4Addr>,
    #[serde(default)]
    pub allow_dedicated_dhcp: bool,
    pub lease_range: Option<LeaseRange>,
    /// HTTP port of the boot listener, bound on `boot_address`.
    #[serde(default = "default_boot_http_port")]
    pub http_port: u16,
    /// Directory dnsmasq serves over TFTP. Holds only the iPXE bootstraps.
    #[serde(default = "default_tftp_root")]
    pub tftp_root: PathBuf,
    /// dnsmasq lease database (dedicated mode only).
    #[serde(default = "default_lease_file")]
    pub lease_file: PathBuf,
    #[serde(default)]
    pub bootstrap: BootstrapConfig,
    /// New clients are recorded only while fewer than this many wait for
    /// enrollment, so spoofed boot requests cannot fill the catalog.
    #[serde(default = "default_max_discovered")]
    pub max_discovered: u32,
    /// Further boot segments (other NICs or VLANs), each with its own boot
    /// listener on its own address. They share the TFTP root, bootstraps,
    /// HTTP port and lease file of the primary segment above.
    #[serde(default)]
    pub segments: Vec<SegmentConfig>,
}

/// One further boot segment, `[[boot.segments]]`.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SegmentConfig {
    /// 1 to 32 of `a-z 0-9 -`; used in dnsmasq tags and logs.
    pub name: String,
    pub mode: BootMode,
    /// For example `enp3s0.20` or `vlan20`.
    pub interface: String,
    /// The 802.1Q VLAN ID this segment is on, for the record and the
    /// support matrix. Diskora does not create VLAN interfaces.
    #[serde(default)]
    pub vlan: Option<u16>,
    pub subnet: Ipv4Net,
    pub boot_address: Ipv4Addr,
    pub gateway: Option<Ipv4Addr>,
    #[serde(default)]
    pub allow_dedicated_dhcp: bool,
    pub lease_range: Option<LeaseRange>,
}

/// iPXE bootstrap filenames inside `tftp_root`, by firmware type.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BootstrapConfig {
    /// Legacy BIOS PXE (client-arch 0).
    #[serde(default = "default_bios_bootstrap")]
    pub bios: String,
    /// x86-64 UEFI (client-arch 7 and 9).
    #[serde(default = "default_efi_bootstrap")]
    pub efi_x86_64: String,
}

impl Default for BootstrapConfig {
    fn default() -> Self {
        Self {
            bios: default_bios_bootstrap(),
            efi_x86_64: default_efi_bootstrap(),
        }
    }
}

impl Default for BootConfig {
    fn default() -> Self {
        Self {
            mode: BootMode::Disabled,
            interface: None,
            subnet: None,
            boot_address: None,
            gateway: None,
            allow_dedicated_dhcp: false,
            lease_range: None,
            http_port: DEFAULT_BOOT_HTTP_PORT,
            tftp_root: default_tftp_root(),
            lease_file: default_lease_file(),
            bootstrap: BootstrapConfig::default(),
            max_discovered: default_max_discovered(),
            segments: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LeaseRange {
    pub start: Ipv4Addr,
    pub end: Ipv4Addr,
}

impl LeaseRange {
    pub fn contains(&self, addr: Ipv4Addr) -> bool {
        self.start <= addr && addr <= self.end
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProfilesConfig {
    #[serde(rename = "linux-diagnostic")]
    pub linux_diagnostic: Option<DiagnosticProfileConfig>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DiagnosticProfileConfig {
    pub kernel: ArtifactConfig,
    pub initrd: ArtifactConfig,
    #[serde(default = "default_diagnostic_cmdline")]
    pub cmdline: String,
}

/// A boot artifact pinned by SHA-256. The server refuses to serve bytes that
/// do not match.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArtifactConfig {
    pub path: PathBuf,
    pub sha256: String,
}

/// Network settings that every enabled boot mode has, after validation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnabledBoot {
    /// `primary` for `[boot]`, else the segment's name.
    pub name: String,
    pub vlan: Option<u16>,
    pub mode: BootMode,
    pub interface: String,
    pub subnet: Ipv4Net,
    pub boot_address: Ipv4Addr,
    pub gateway: Option<Ipv4Addr>,
    /// Present only in dedicated mode.
    pub lease_range: Option<LeaseRange>,
    pub http_port: u16,
    pub tftp_root: PathBuf,
    pub lease_file: PathBuf,
    pub bootstrap: BootstrapConfig,
}

impl EnabledBoot {
    pub fn listen_addr(&self) -> SocketAddr {
        SocketAddr::from((self.boot_address, self.http_port))
    }

    pub fn base_url(&self) -> String {
        format!("http://{}:{}", self.boot_address, self.http_port)
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("cannot read {path}: {source}")]
    Read {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("cannot parse configuration: {0}")]
    Parse(String),
    #[error(
        "admin.listen {0} is not a loopback address; remote management needs [admin.tls] (cert_file and key_file)"
    )]
    AdminNotLoopback(SocketAddr),
    #[error("catalog.path must not be empty")]
    EmptyCatalogPath,
    #[error("boot.interface must be set to a non-blank interface name when boot.mode = \"{0}\"")]
    BlankInterface(&'static str),
    #[error("boot.interface {0:?} is not a valid interface name")]
    InvalidInterface(String),
    #[error("boot.subnet must be set when boot.mode = \"{0}\"")]
    MissingSubnet(&'static str),
    #[error("boot.subnet {subnet} has host bits set; use {canonical}")]
    SubnetNotCanonical { subnet: Ipv4Net, canonical: Ipv4Net },
    #[error("boot.boot_address must be set when boot.mode = \"{0}\"")]
    MissingBootAddress(&'static str),
    #[error("boot.boot_address {address} is outside boot.subnet {subnet}")]
    BootAddressOutsideSubnet { address: Ipv4Addr, subnet: Ipv4Net },
    #[error("boot.boot_address {0} is the network or broadcast address of its subnet")]
    BootAddressReserved(Ipv4Addr),
    #[error("boot.gateway {address} is outside boot.subnet {subnet}")]
    GatewayOutsideSubnet { address: Ipv4Addr, subnet: Ipv4Net },
    #[error("boot.http_port must not be 0")]
    ZeroHttpPort,
    #[error("boot.max_discovered must be 1 to 1000000")]
    InvalidMaxDiscovered,
    #[error("[backup] needs [storage]: image versions are exported through the helper")]
    BackupWithoutStorage,
    #[error("backup.dir must be an absolute path")]
    RelativeBackupDir,
    #[error("backup.max_age_hours must be 1 to 8760")]
    InvalidBackupAge,
    #[error("alerts.interval_seconds must be 10 to 3600")]
    InvalidAlertInterval,
    #[error("alerts.webhook_url must be an http:// or https:// URL")]
    InvalidWebhook,
    #[error("[[boot.segments]] need the primary [boot] segment enabled")]
    SegmentsWithoutPrimary,
    #[error("boot segment name {0:?} must be 1-32 of a-z, 0-9, '-' and not \"primary\"")]
    InvalidSegmentName(String),
    #[error("two boot segments are named {0:?}")]
    DuplicateSegment(String),
    #[error("boot segment {name:?}: {source}")]
    Segment {
        name: String,
        source: Box<ConfigError>,
    },
    #[error("mode must be proxy or dedicated")]
    SegmentDisabled,
    #[error("vlan must be 1 to 4094")]
    InvalidVlan,
    #[error("interface is already used by segment {0:?}")]
    SegmentInterfaceClash(String),
    #[error("boot_address is already used by segment {0:?}")]
    SegmentAddressClash(String),
    #[error("subnet overlaps segment {0:?}")]
    SegmentSubnetOverlap(String),
    #[error(
        "boot.mode = \"dedicated\" runs a DHCP server; set boot.allow_dedicated_dhcp = true \
         only on an approved isolated subnet"
    )]
    DedicatedDhcpNotAllowed,
    #[error("boot.lease_range is required when boot.mode = \"dedicated\"")]
    MissingLeaseRange,
    #[error(
        "boot.lease_range is only valid when boot.mode = \"dedicated\" (mode is \"{0}\"); \
         the existing DHCP service allocates addresses in proxy mode"
    )]
    LeaseRangeNotAllowed(&'static str),
    #[error("boot.lease_range start {start} is after end {end}")]
    LeaseRangeOrder { start: Ipv4Addr, end: Ipv4Addr },
    #[error("boot.lease_range address {address} is outside boot.subnet {subnet}")]
    LeaseRangeOutsideSubnet { address: Ipv4Addr, subnet: Ipv4Net },
    #[error("boot.lease_range must exclude the network and broadcast addresses")]
    LeaseRangeIncludesReserved,
    #[error("boot.lease_range must exclude boot.boot_address {0}")]
    LeaseRangeIncludesBootAddress(Ipv4Addr),
    #[error("boot.lease_range must exclude boot.gateway {0}")]
    LeaseRangeIncludesGateway(Ipv4Addr),
    #[error(
        "[profiles.linux-diagnostic] or [storage] must be configured when boot.mode = \"{0}\""
    )]
    MissingDiagnosticProfile(&'static str),
    #[error("profiles.linux-diagnostic.{0}.sha256 must be 64 lowercase hex digits")]
    InvalidSha256(&'static str),
    #[error("profiles.linux-diagnostic.{0}.path must not be empty")]
    EmptyArtifactPath(&'static str),
    #[error("boot.bootstrap.{0} must be a plain file name (letters, digits, '.', '_', '-')")]
    InvalidBootstrapName(&'static str),
    #[error("boot.{0} must be an absolute path without spaces or '#'")]
    UnsafeBootPath(&'static str),
    #[error("profiles.linux-diagnostic.cmdline must be a single line of printable ASCII")]
    InvalidCmdline,
    #[error("storage.portal {0} must name a specific address and a nonzero port")]
    InvalidPortal(SocketAddrV4),
    #[error("storage.{0} must be greater than 0 and at most 100")]
    InvalidThreshold(&'static str),
    #[error("storage.snapshot_retention must be 1 to 100")]
    InvalidRetention,
    #[error("storage.job_workers must be 1 to 16")]
    InvalidWorkers,
    #[error("storage.helper_socket must be an absolute path")]
    RelativeHelperSocket,
    #[error("{0}")]
    InvalidBootstorm(&'static str),
    #[error("admin.allowed_origins entry {0:?} must be scheme://host[:port] with no path")]
    InvalidOrigin(String),
    #[error("agents.listen {0} must name a specific address and a nonzero port")]
    InvalidAgentListen(SocketAddr),
    #[error("agents.listen {0} must differ from admin.listen")]
    AgentListenClash(SocketAddr),
    #[error("agents.heartbeat_seconds must be 5 to 3600")]
    InvalidHeartbeat,
    #[error("agents.action_ttl_seconds must be 60 to 86400 and at least two heartbeats")]
    InvalidActionTtl,
    #[error(
        "without [agents.tls], agent tokens travel in clear text; configure [agents.tls], or set agents.allow_plaintext = true only on an isolated management segment"
    )]
    AgentPlaintextNotAllowed,
}

impl ServerConfig {
    /// Reads and parses a TOML file. Does not validate; call [`Self::validate`].
    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        let text = std::fs::read_to_string(path).map_err(|source| ConfigError::Read {
            path: path.to_path_buf(),
            source,
        })?;
        Self::from_toml(&text)
    }

    pub fn from_toml(text: &str) -> Result<Self, ConfigError> {
        toml::from_str(text).map_err(|e| ConfigError::Parse(e.to_string()))
    }

    /// Reads, parses, and validates in one step.
    pub fn load_validated(path: &Path) -> Result<Self, ConfigError> {
        let config = Self::load(path)?;
        config.validate()?;
        Ok(config)
    }

    pub fn validate(&self) -> Result<(), ConfigError> {
        if !self.admin.listen.ip().is_loopback() && self.admin.tls.is_none() {
            return Err(ConfigError::AdminNotLoopback(self.admin.listen));
        }
        if self.catalog.path.as_os_str().is_empty() {
            return Err(ConfigError::EmptyCatalogPath);
        }
        self.enabled_segments()?;
        if let Some(storage) = &self.storage {
            validate_storage(storage)?;
        }
        if let Some(profile) = &self.profiles.linux_diagnostic {
            validate_profile(profile)?;
        }
        for origin in &self.admin.allowed_origins {
            if !valid_origin(origin) {
                return Err(ConfigError::InvalidOrigin(origin.clone()));
            }
        }
        if let Some(agents) = &self.agents {
            self.validate_agents(agents)?;
        }
        if let Some(backup) = &self.backup {
            if self.storage.is_none() {
                return Err(ConfigError::BackupWithoutStorage);
            }
            if !is_absolute_unixlike(&backup.dir) {
                return Err(ConfigError::RelativeBackupDir);
            }
            if !(1..=8760).contains(&backup.max_age_hours) {
                return Err(ConfigError::InvalidBackupAge);
            }
        }
        if !(10..=3600).contains(&self.alerts.interval_seconds) {
            return Err(ConfigError::InvalidAlertInterval);
        }
        if let Some(url) = &self.alerts.webhook_url {
            if !(url.starts_with("http://") || url.starts_with("https://")) || url.len() > 2048 {
                return Err(ConfigError::InvalidWebhook);
            }
        }
        Ok(())
    }

    fn validate_agents(&self, agents: &AgentsConfig) -> Result<(), ConfigError> {
        if agents.listen.ip().is_unspecified() || agents.listen.port() == 0 {
            return Err(ConfigError::InvalidAgentListen(agents.listen));
        }
        if agents.listen == self.admin.listen {
            return Err(ConfigError::AgentListenClash(agents.listen));
        }
        if !(5..=3600).contains(&agents.heartbeat_seconds) {
            return Err(ConfigError::InvalidHeartbeat);
        }
        if !(60..=86400).contains(&agents.action_ttl_seconds)
            || agents.action_ttl_seconds < agents.heartbeat_seconds * 2
        {
            return Err(ConfigError::InvalidActionTtl);
        }
        if agents.tls.is_none() && !agents.allow_plaintext {
            return Err(ConfigError::AgentPlaintextNotAllowed);
        }
        Ok(())
    }

    /// The validated boot network, or `None` when boot is disabled.
    pub fn enabled_boot(&self) -> Result<Option<EnabledBoot>, ConfigError> {
        self.validate_boot()
    }

    /// Every enabled boot segment, the primary first. Empty when boot is
    /// disabled.
    pub fn enabled_segments(&self) -> Result<Vec<EnabledBoot>, ConfigError> {
        let Some(primary) = self.validate_boot()? else {
            return Ok(Vec::new());
        };
        let mut all = vec![primary];
        for seg in &self.boot.segments {
            let wrap = |source: ConfigError| ConfigError::Segment {
                name: seg.name.clone(),
                source: Box::new(source),
            };
            if !valid_segment_name(&seg.name) || seg.name == PRIMARY_SEGMENT {
                return Err(ConfigError::InvalidSegmentName(seg.name.clone()));
            }
            if seg.vlan.is_some_and(|v| !(1..=4094).contains(&v)) {
                return Err(wrap(ConfigError::InvalidVlan));
            }
            if !seg.mode.is_enabled() {
                return Err(wrap(ConfigError::SegmentDisabled));
            }
            let as_boot = BootConfig {
                mode: seg.mode,
                interface: Some(seg.interface.clone()),
                subnet: Some(seg.subnet),
                boot_address: Some(seg.boot_address),
                gateway: seg.gateway,
                allow_dedicated_dhcp: seg.allow_dedicated_dhcp,
                lease_range: seg.lease_range,
                segments: Vec::new(),
                ..self.boot.clone()
            };
            let mut enabled = self
                .validate_boot_config(&as_boot)
                .map_err(wrap)?
                .expect("an enabled mode yields a segment");
            enabled.name = seg.name.clone();
            enabled.vlan = seg.vlan;
            for other in &all {
                if other.name == enabled.name {
                    return Err(ConfigError::DuplicateSegment(enabled.name.clone()));
                }
                if other.interface == enabled.interface {
                    return Err(wrap(ConfigError::SegmentInterfaceClash(other.name.clone())));
                }
                if other.boot_address == enabled.boot_address {
                    return Err(wrap(ConfigError::SegmentAddressClash(other.name.clone())));
                }
                if other.subnet.contains(&enabled.subnet.network())
                    || enabled.subnet.contains(&other.subnet.network())
                {
                    return Err(wrap(ConfigError::SegmentSubnetOverlap(other.name.clone())));
                }
            }
            all.push(enabled);
        }
        Ok(all)
    }

    fn validate_boot(&self) -> Result<Option<EnabledBoot>, ConfigError> {
        if !self.boot.mode.is_enabled() && !self.boot.segments.is_empty() {
            return Err(ConfigError::SegmentsWithoutPrimary);
        }
        self.validate_boot_config(&self.boot)
    }

    fn validate_boot_config(&self, boot: &BootConfig) -> Result<Option<EnabledBoot>, ConfigError> {
        let mode = boot.mode.as_str();

        if !boot.mode.is_enabled() {
            if boot.lease_range.is_some() {
                return Err(ConfigError::LeaseRangeNotAllowed(mode));
            }
            return Ok(None);
        }

        let interface = boot
            .interface
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or(ConfigError::BlankInterface(mode))?;
        if !valid_interface_name(interface) {
            return Err(ConfigError::InvalidInterface(interface.to_owned()));
        }

        let subnet = boot.subnet.ok_or(ConfigError::MissingSubnet(mode))?;
        if subnet != subnet.trunc() {
            return Err(ConfigError::SubnetNotCanonical {
                subnet,
                canonical: subnet.trunc(),
            });
        }

        let boot_address = boot
            .boot_address
            .ok_or(ConfigError::MissingBootAddress(mode))?;
        if !subnet.contains(&boot_address) {
            return Err(ConfigError::BootAddressOutsideSubnet {
                address: boot_address,
                subnet,
            });
        }
        if is_reserved(subnet, boot_address) {
            return Err(ConfigError::BootAddressReserved(boot_address));
        }

        if let Some(gateway) = boot.gateway {
            if !subnet.contains(&gateway) {
                return Err(ConfigError::GatewayOutsideSubnet {
                    address: gateway,
                    subnet,
                });
            }
        }

        if boot.http_port == 0 {
            return Err(ConfigError::ZeroHttpPort);
        }
        if !(1..=1_000_000).contains(&boot.max_discovered) {
            return Err(ConfigError::InvalidMaxDiscovered);
        }

        match boot.mode {
            BootMode::Proxy => {
                if boot.lease_range.is_some() {
                    return Err(ConfigError::LeaseRangeNotAllowed(mode));
                }
            }
            BootMode::Dedicated => {
                if !boot.allow_dedicated_dhcp {
                    return Err(ConfigError::DedicatedDhcpNotAllowed);
                }
                let range = boot.lease_range.ok_or(ConfigError::MissingLeaseRange)?;
                validate_lease_range(range, subnet, boot_address, boot.gateway)?;
            }
            BootMode::Disabled => unreachable!("handled above"),
        }

        for (name, file) in [
            ("bios", &boot.bootstrap.bios),
            ("efi_x86_64", &boot.bootstrap.efi_x86_64),
        ] {
            if !valid_file_name(file) {
                return Err(ConfigError::InvalidBootstrapName(name));
            }
        }
        // Rendered into the dnsmasq config, which has no notion of our cwd.
        for (name, path) in [
            ("tftp_root", &boot.tftp_root),
            ("lease_file", &boot.lease_file),
        ] {
            if !is_absolute_unixlike(path) || !is_safe_config_path(path) {
                return Err(ConfigError::UnsafeBootPath(name));
            }
        }

        // Something to boot: the diagnostic payload, system disks, or both.
        if self.profiles.linux_diagnostic.is_none() && self.storage.is_none() {
            return Err(ConfigError::MissingDiagnosticProfile(mode));
        }

        Ok(Some(EnabledBoot {
            name: PRIMARY_SEGMENT.to_owned(),
            vlan: None,
            mode: boot.mode,
            interface: interface.to_owned(),
            subnet,
            boot_address,
            gateway: boot.gateway,
            lease_range: boot
                .lease_range
                .filter(|_| boot.mode == BootMode::Dedicated),
            http_port: boot.http_port,
            tftp_root: boot.tftp_root.clone(),
            lease_file: boot.lease_file.clone(),
            bootstrap: boot.bootstrap.clone(),
        }))
    }
}

fn validate_lease_range(
    range: LeaseRange,
    subnet: Ipv4Net,
    boot_address: Ipv4Addr,
    gateway: Option<Ipv4Addr>,
) -> Result<(), ConfigError> {
    for address in [range.start, range.end] {
        if !subnet.contains(&address) {
            return Err(ConfigError::LeaseRangeOutsideSubnet { address, subnet });
        }
    }
    if range.start > range.end {
        return Err(ConfigError::LeaseRangeOrder {
            start: range.start,
            end: range.end,
        });
    }
    if is_reserved(subnet, range.start) || is_reserved(subnet, range.end) {
        return Err(ConfigError::LeaseRangeIncludesReserved);
    }
    if range.contains(boot_address) {
        return Err(ConfigError::LeaseRangeIncludesBootAddress(boot_address));
    }
    if let Some(gateway) = gateway {
        if range.contains(gateway) {
            return Err(ConfigError::LeaseRangeIncludesGateway(gateway));
        }
    }
    Ok(())
}

fn validate_storage(storage: &StorageConfig) -> Result<(), ConfigError> {
    if storage.portal.ip().is_unspecified() || storage.portal.port() == 0 {
        return Err(ConfigError::InvalidPortal(storage.portal));
    }
    for (name, value) in [
        ("max_data_percent", storage.max_data_percent),
        ("max_metadata_percent", storage.max_metadata_percent),
    ] {
        if !(value > 0.0 && value <= 100.0) {
            return Err(ConfigError::InvalidThreshold(name));
        }
    }
    if !(1..=100).contains(&storage.snapshot_retention) {
        return Err(ConfigError::InvalidRetention);
    }
    if !(1..=16).contains(&storage.job_workers) {
        return Err(ConfigError::InvalidWorkers);
    }
    if !is_absolute_unixlike(&storage.helper_socket) {
        return Err(ConfigError::RelativeHelperSocket);
    }
    storage
        .bootstorm
        .validate()
        .map_err(ConfigError::InvalidBootstorm)?;
    Ok(())
}

fn validate_profile(profile: &DiagnosticProfileConfig) -> Result<(), ConfigError> {
    for (name, artifact) in [("kernel", &profile.kernel), ("initrd", &profile.initrd)] {
        if artifact.path.as_os_str().is_empty() {
            return Err(ConfigError::EmptyArtifactPath(name));
        }
        if !is_sha256_hex(&artifact.sha256) {
            return Err(ConfigError::InvalidSha256(name));
        }
    }
    if !profile.cmdline.bytes().all(|b| (0x20..0x7f).contains(&b)) {
        return Err(ConfigError::InvalidCmdline);
    }
    Ok(())
}

/// Network and broadcast addresses are unusable for hosts on /30 and wider.
fn is_reserved(subnet: Ipv4Net, addr: Ipv4Addr) -> bool {
    subnet.prefix_len() <= 30 && (addr == subnet.network() || addr == subnet.broadcast())
}

fn valid_interface_name(name: &str) -> bool {
    name.len() <= MAX_INTERFACE_LEN
        && name != "."
        && name != ".."
        && name
            .bytes()
            .all(|b| b.is_ascii_graphic() && b != b'/' && b != b':')
}

fn valid_segment_name(name: &str) -> bool {
    (1..=32).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

fn valid_file_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && !name.starts_with('.')
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// The target is a Linux host; accept `/...` even when validating on Windows.
pub(crate) fn is_absolute_unixlike(path: &Path) -> bool {
    path.is_absolute() || path.to_str().is_some_and(|s| s.starts_with('/'))
}

/// Paths rendered into dnsmasq config must not break its line syntax.
fn is_safe_config_path(path: &Path) -> bool {
    path.to_str()
        .is_some_and(|s| s.bytes().all(|b| b.is_ascii_graphic() && b != b'#'))
}

/// `scheme://host[:port]`, as browsers send in `Origin`.
fn valid_origin(origin: &str) -> bool {
    let Some((scheme, rest)) = origin.split_once("://") else {
        return false;
    };
    !scheme.is_empty()
        && scheme.bytes().all(|b| b.is_ascii_lowercase())
        && !rest.is_empty()
        && rest.len() <= 255
        && rest
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b':' | b'[' | b']'))
}

pub fn is_sha256_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn default_admin_listen() -> SocketAddr {
    DEFAULT_ADMIN_LISTEN.parse().expect("valid default")
}

fn default_token_file() -> PathBuf {
    PathBuf::from("/etc/diskora/admin.token")
}

fn default_boot_http_port() -> u16 {
    DEFAULT_BOOT_HTTP_PORT
}

fn default_tftp_root() -> PathBuf {
    PathBuf::from("/var/lib/diskora/tftp")
}

fn default_lease_file() -> PathBuf {
    PathBuf::from("/var/lib/diskora/dnsmasq.leases")
}

fn default_bios_bootstrap() -> String {
    "undionly.kpxe".to_owned()
}

fn default_efi_bootstrap() -> String {
    "ipxe.efi".to_owned()
}

fn default_helper_socket() -> PathBuf {
    PathBuf::from("/run/diskora/helper.sock")
}

fn default_max_data_percent() -> f64 {
    85.0
}

fn default_max_metadata_percent() -> f64 {
    75.0
}

fn default_snapshot_retention() -> u32 {
    7
}

fn default_job_workers() -> usize {
    2
}

fn default_backup_max_age() -> u32 {
    26
}

fn default_alert_interval() -> u32 {
    60
}

fn default_max_discovered() -> u32 {
    1024
}

fn default_heartbeat_seconds() -> u32 {
    30
}

fn default_action_ttl_seconds() -> u32 {
    600
}

fn default_diagnostic_cmdline() -> String {
    "console=tty0 console=ttyS0,115200n8".to_owned()
}
