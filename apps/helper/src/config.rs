//! Helper configuration: what it may touch, and who may ask.
//!
//! This file is the helper's own allowlist. It is separate from the control
//! plane's configuration so that a compromised control plane still cannot
//! name another volume group, pool, portal, or directory.

use std::net::{Ipv4Addr, SocketAddrV4};
use std::path::{Path, PathBuf};

use diskora_storage::IqnPrefix;
use serde::Deserialize;

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HelperConfig {
    #[serde(default = "default_socket")]
    pub socket: PathBuf,
    /// Group that owns the socket (mode 0660). Usually the service user's
    /// primary group.
    pub socket_gid: Option<u32>,
    /// Peer UIDs allowed to send requests, besides root.
    pub allowed_uids: Vec<u32>,
    pub volume_group: String,
    pub thin_pool: String,
    /// The one iSCSI portal targets are bound to, `IPv4:port`.
    pub portal: SocketAddrV4,
    pub iqn_prefix: IqnPrefix,
    /// Directories an import may read from. Sources may be nested inside.
    #[serde(default)]
    pub import_dirs: Vec<PathBuf>,
    /// Directories an export may create files in, as direct children only.
    #[serde(default)]
    pub export_dirs: Vec<PathBuf>,
    #[serde(default = "default_configfs")]
    pub configfs: PathBuf,
    #[serde(default = "default_max_volume")]
    pub max_volume_bytes: u64,
    /// An LV in the same volume group, on a fast device (NVMe), that may be
    /// attached as a writethrough read cache in front of the thin pool's data.
    /// The operator creates it; the helper only attaches and detaches it.
    pub cache_volume: Option<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("cannot read {path}: {source}")]
    Read {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("cannot parse helper configuration: {0}")]
    Parse(String),
    #[error(
        "{0} must be an LVM name (letters, digits, '+', '_', '.', '-'; not starting with '-')"
    )]
    LvmName(&'static str),
    #[error("portal {0} must name a specific address, not 0.0.0.0")]
    UnspecifiedPortal(SocketAddrV4),
    #[error("allowed_uids must list the control-plane user")]
    NoAllowedUids,
    #[error("{0} must be an absolute path")]
    RelativePath(String),
    #[error("max_volume_bytes must be positive")]
    ZeroMaxVolume,
    #[error("cache_volume must be an LVM name that is neither the thin pool nor a dsk- volume")]
    CacheVolume,
}

impl HelperConfig {
    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        let text = std::fs::read_to_string(path).map_err(|source| ConfigError::Read {
            path: path.to_path_buf(),
            source,
        })?;
        let config: Self = toml::from_str(&text).map_err(|e| ConfigError::Parse(e.to_string()))?;
        config.validate()?;
        Ok(config)
    }

    pub fn validate(&self) -> Result<(), ConfigError> {
        if !lvm_name_ok(&self.volume_group) {
            return Err(ConfigError::LvmName("volume_group"));
        }
        if !lvm_name_ok(&self.thin_pool) {
            return Err(ConfigError::LvmName("thin_pool"));
        }
        if self.portal.ip() == &Ipv4Addr::UNSPECIFIED {
            return Err(ConfigError::UnspecifiedPortal(self.portal));
        }
        if self.allowed_uids.is_empty() {
            return Err(ConfigError::NoAllowedUids);
        }
        if self.max_volume_bytes == 0 {
            return Err(ConfigError::ZeroMaxVolume);
        }
        if let Some(cache) = &self.cache_volume {
            if !lvm_name_ok(cache)
                || cache == &self.thin_pool
                || cache.starts_with(diskora_storage::names::OWNED_PREFIX)
            {
                return Err(ConfigError::CacheVolume);
            }
        }
        let paths = std::iter::once(("socket", &self.socket))
            .chain(std::iter::once(("configfs", &self.configfs)))
            .chain(self.import_dirs.iter().map(|p| ("import_dirs", p)))
            .chain(self.export_dirs.iter().map(|p| ("export_dirs", p)));
        for (name, path) in paths {
            if !(path.is_absolute() || path.to_str().is_some_and(|s| s.starts_with('/'))) {
                return Err(ConfigError::RelativePath(format!(
                    "{name} entry {}",
                    path.display()
                )));
            }
        }
        Ok(())
    }

    pub fn device_path(&self, volume: &str) -> PathBuf {
        PathBuf::from(format!("/dev/{}/{volume}", self.volume_group))
    }
}

fn lvm_name_ok(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 127
        && !s.starts_with('-')
        && s != "."
        && s != ".."
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'_' | b'.' | b'-'))
}

fn default_socket() -> PathBuf {
    PathBuf::from("/run/diskora/helper.sock")
}

fn default_configfs() -> PathBuf {
    PathBuf::from("/sys/kernel/config/target")
}

fn default_max_volume() -> u64 {
    4 << 40
}

#[cfg(test)]
mod tests {
    use super::*;

    const BASE: &str = r#"
allowed_uids = [998]
volume_group = "diskora"
thin_pool = "pool"
portal = "192.168.80.1:3260"
iqn_prefix = "iqn.2026-11.invalid.diskora"
import_dirs = ["/var/lib/diskora/import"]
export_dirs = ["/var/lib/diskora/export"]
"#;

    fn parse(text: &str) -> Result<HelperConfig, ConfigError> {
        let c: HelperConfig =
            toml::from_str(text).map_err(|e| ConfigError::Parse(e.to_string()))?;
        c.validate()?;
        Ok(c)
    }

    #[test]
    fn accepts_base() {
        let c = parse(BASE).unwrap();
        assert_eq!(c.socket, PathBuf::from("/run/diskora/helper.sock"));
        assert_eq!(
            c.device_path("dsk-i-1"),
            PathBuf::from("/dev/diskora/dsk-i-1")
        );
    }

    #[test]
    fn example_config_is_valid() {
        let text = include_str!("../../../config/helper.example.toml");
        let c = parse(text).unwrap();
        assert_eq!(c.volume_group, "diskora");
        assert_eq!(c.socket, PathBuf::from("/run/diskora/helper.sock"));
    }

    #[test]
    fn rejects_unsafe() {
        for (from, to) in [
            ("volume_group = \"diskora\"", "volume_group = \"../x\""),
            ("thin_pool = \"pool\"", "thin_pool = \"-pool\""),
            ("192.168.80.1:3260", "0.0.0.0:3260"),
            ("allowed_uids = [998]", "allowed_uids = []"),
            ("\"/var/lib/diskora/import\"", "\"relative/import\""),
            ("iqn.2026-11.invalid.diskora", "iqn.bad"),
            (
                "thin_pool = \"pool\"",
                "thin_pool = \"pool\"\ncache_volume = \"pool\"",
            ),
            (
                "thin_pool = \"pool\"",
                "thin_pool = \"pool\"\ncache_volume = \"dsk-c\"",
            ),
            (
                "thin_pool = \"pool\"",
                "thin_pool = \"pool\"\ncache_volume = \"../x\"",
            ),
        ] {
            let text = BASE.replace(from, to);
            assert!(parse(&text).is_err(), "{to}");
        }
        assert!(parse(&format!("{BASE}\nshell = \"/bin/sh\"")).is_err());
    }
}
