//! Diskora control plane.
//!
//! v0.1.0 scope: validated configuration, client discovery and enrollment,
//! a loopback admin API, and a boot listener that serves iPXE scripts for a
//! single checksum-pinned Linux diagnostic profile.

pub mod api;
pub mod auth;
pub mod boot;
pub mod config;
pub mod db;
pub mod dnsmasq;
pub mod mac;
pub mod server;

pub use config::{ConfigError, ServerConfig};
pub use mac::MacAddress;
