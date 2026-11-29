//! Diskora control plane.
//!
//! Validated configuration, client discovery and enrollment, a loopback admin
//! API, and a boot listener that serves iPXE scripts: a checksum-pinned Linux
//! diagnostic profile, and system-disk boot from private iSCSI volumes managed
//! through the restricted storage helper ([`storage`]).

pub mod access;
pub mod agent_api;
pub mod alerts;
pub mod api;
pub mod auth;
pub mod boot;
pub mod config;
pub mod db;
pub mod dnsmasq;
pub mod doctor;
pub mod events;
pub mod fleet;
pub mod limits;
pub mod mac;
pub mod notify;
pub mod server;
pub mod storage;
pub mod tls;
pub mod upgrade;

pub use config::{ConfigError, ServerConfig};
pub use mac::MacAddress;
