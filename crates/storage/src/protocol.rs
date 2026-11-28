//! The helper socket protocol.
//!
//! One request per connection, as a single JSON line. The helper answers with
//! zero or more `progress` frames and then exactly one `ok` or `error` frame,
//! each a JSON line. Requests are a closed set of typed operations: anything
//! that does not parse into [`Request`] is refused before the helper acts.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::names::{ChapCredentials, Iqn, TargetName, VolumeName};

/// Longest request line the helper reads.
pub const MAX_REQUEST_BYTES: usize = 64 * 1024;

/// Highest LUN a target carries. LUN 0 is the system disk; game disks take
/// 1 to `MAX_LUN`.
pub const MAX_LUN: u8 = 7;

/// A volume as the control plane knows it: the name it chose and the LVM
/// UUID the helper reported at creation. Mutating operations check both, so a
/// volume that was replaced behind Diskora's back is never touched.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VolumeRef {
    pub name: VolumeName,
    pub uuid: String,
}

/// An additional LUN of an export: a game disk next to the system disk.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LunMapping {
    pub lun: u8,
    pub volume: VolumeRef,
}

/// Checks a target's additional LUNs: numbers 1 to [`MAX_LUN`], no number or
/// volume twice, and none of them the LUN 0 volume.
pub fn check_luns(lun0: &VolumeName, luns: &[LunMapping]) -> Result<(), String> {
    let mut numbers = std::collections::BTreeSet::new();
    let mut volumes = std::collections::BTreeSet::new();
    for m in luns {
        if m.lun == 0 || m.lun > MAX_LUN {
            return Err(format!("LUN {} is outside 1..={MAX_LUN}", m.lun));
        }
        if !numbers.insert(m.lun) {
            return Err(format!("LUN {} is mapped twice", m.lun));
        }
        if &m.volume.name == lun0 || !volumes.insert(m.volume.name.clone()) {
            return Err(format!("{} is mapped twice", m.volume.name));
        }
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SourceFormat {
    Raw,
    Vhd,
    Vhdx,
}

impl SourceFormat {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Raw => "raw",
            Self::Vhd => "vhd",
            Self::Vhdx => "vhdx",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum Request {
    /// Thin pool size and data/metadata usage.
    PoolStatus {},
    /// Every Diskora-owned volume in the approved pool.
    VolumeList {},
    VolumeCreate {
        name: VolumeName,
        size_bytes: u64,
    },
    /// A writable thin snapshot of `source`.
    VolumeSnapshot {
        source: VolumeRef,
        name: VolumeName,
    },
    /// Make a volume read-only. Used for published bases and snapshots.
    VolumeProtect {
        volume: VolumeRef,
    },
    /// Refused while the volume is open or exported.
    VolumeRemove {
        volume: VolumeRef,
    },
    /// Size of an import source (a file inside an approved import directory).
    SourceInspect {
        path: PathBuf,
        format: SourceFormat,
    },
    /// Discard the volume, then write the source onto it, flush, and verify.
    VolumeImport {
        volume: VolumeRef,
        path: PathBuf,
        format: SourceFormat,
    },
    /// Incremental update: make `volume` (a writable snapshot of the previous
    /// version) equal to a RAW source of exactly the volume's size, writing
    /// only the blocks that differ, then flush and verify. Thin snapshots
    /// share every block that is not written, so an update costs the space of
    /// what changed.
    VolumeSync {
        volume: VolumeRef,
        path: PathBuf,
    },
    /// Partition the volume (GPT: ESP, MSR, Windows), apply a WIM image and
    /// copy its UEFI boot manager files.
    WimDeploy {
        volume: VolumeRef,
        path: PathBuf,
        index: u32,
    },
    /// BLAKE3 of the first `length` bytes, read back from the device.
    VolumeDigest {
        volume: VolumeRef,
        length: u64,
    },
    /// Copy the first `length` bytes to a new file in an approved export
    /// directory.
    VolumeExport {
        volume: VolumeRef,
        length: u64,
        path: PathBuf,
    },
    /// Export `volume` as LUN 0 of target `name`, with an explicit ACL for
    /// `initiator` and one-way CHAP, and exactly `luns` as its other LUNs.
    /// Idempotent for the same arguments. Adding a LUN is allowed while a
    /// session is logged in; removing or remapping one answers `busy` then,
    /// and changes nothing.
    TargetEnsure {
        name: TargetName,
        volume: VolumeRef,
        initiator: Iqn,
        chap: ChapCredentials,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        luns: Vec<LunMapping>,
    },
    /// Verified detach: block new logins, confirm no session remains, then
    /// remove the export. Answers `busy` and restores the export when a
    /// session is still logged in.
    TargetRemove {
        name: TargetName,
    },
    /// Initiators currently logged in to target `name`.
    TargetSessions {
        name: TargetName,
    },
    /// Every Diskora-owned export.
    TargetList {},
    /// The optional read cache in front of the thin pool's data.
    CacheStatus {},
    /// Put the configured cache volume in front of the thin pool's data, in
    /// writethrough mode: a write is acknowledged only once it is on the
    /// pool, so the cache never holds the only copy of anything.
    CacheAttach {},
    /// Take the cache out of the I/O path and keep its volume.
    CacheDetach {},
}

impl Request {
    pub fn op(&self) -> &'static str {
        match self {
            Self::PoolStatus {} => "pool_status",
            Self::VolumeList {} => "volume_list",
            Self::VolumeCreate { .. } => "volume_create",
            Self::VolumeSnapshot { .. } => "volume_snapshot",
            Self::VolumeProtect { .. } => "volume_protect",
            Self::VolumeRemove { .. } => "volume_remove",
            Self::SourceInspect { .. } => "source_inspect",
            Self::VolumeImport { .. } => "volume_import",
            Self::VolumeSync { .. } => "volume_sync",
            Self::WimDeploy { .. } => "wim_deploy",
            Self::VolumeDigest { .. } => "volume_digest",
            Self::VolumeExport { .. } => "volume_export",
            Self::TargetEnsure { .. } => "target_ensure",
            Self::TargetRemove { .. } => "target_remove",
            Self::TargetSessions { .. } => "target_sessions",
            Self::TargetList {} => "target_list",
            Self::CacheStatus {} => "cache_status",
            Self::CacheAttach {} => "cache_attach",
            Self::CacheDetach {} => "cache_detach",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PoolStatus {
    pub volume_group: String,
    pub thin_pool: String,
    pub size_bytes: u64,
    pub data_percent: f64,
    pub metadata_percent: f64,
}

impl PoolStatus {
    pub fn used_bytes(&self) -> u64 {
        (self.size_bytes as f64 * self.data_percent / 100.0) as u64
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VolumeInfo {
    pub name: VolumeName,
    pub uuid: String,
    pub size_bytes: u64,
    pub origin: Option<String>,
    pub read_only: bool,
    pub open: bool,
}

impl VolumeInfo {
    pub fn reference(&self) -> VolumeRef {
        VolumeRef {
            name: self.name.clone(),
            uuid: self.uuid.clone(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PartitionLayout {
    None,
    Mbr,
    Gpt,
}

impl PartitionLayout {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Mbr => "mbr",
            Self::Gpt => "gpt",
        }
    }

    /// Reads the layout from a disk's first two 512-byte sectors.
    pub fn detect(first_sectors: &[u8]) -> Self {
        if first_sectors.len() >= 520 && &first_sectors[512..520] == b"EFI PART" {
            Self::Gpt
        } else if first_sectors.len() >= 512 && first_sectors[510..512] == [0x55, 0xAA] {
            Self::Mbr
        } else {
            Self::None
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportResult {
    pub virtual_size: u64,
    pub blake3: String,
    pub layout: PartitionLayout,
}

/// What an incremental sync changed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncResult {
    pub virtual_size: u64,
    pub blake3: String,
    pub layout: PartitionLayout,
    /// Bytes compared against the volume.
    pub compared_bytes: u64,
    /// Bytes that differed and were written.
    pub written_bytes: u64,
}

/// An additional LUN as the backend reports it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LunInfo {
    pub lun: u8,
    pub volume: Option<VolumeName>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TargetInfo {
    pub name: TargetName,
    pub iqn: Iqn,
    /// LUN 0.
    pub volume: Option<VolumeName>,
    /// LUNs 1 and up, in order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub luns: Vec<LunInfo>,
    pub initiators: Vec<Iqn>,
    pub logged_in: Vec<Iqn>,
    pub enabled: bool,
    pub portal: String,
}

/// dm-cache state and counters, as LVM reports them. Counters are blocks
/// since the cache was last activated.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CacheStatus {
    /// A cache volume is named in the helper's configuration.
    pub configured: bool,
    pub attached: bool,
    pub cache_volume: Option<String>,
    pub mode: Option<String>,
    pub size_bytes: Option<u64>,
    pub total_blocks: Option<u64>,
    pub used_blocks: Option<u64>,
    pub dirty_blocks: Option<u64>,
    pub read_hits: Option<u64>,
    pub read_misses: Option<u64>,
    pub write_hits: Option<u64>,
    pub write_misses: Option<u64>,
}

impl CacheStatus {
    /// Read hits over all reads, when any reads were counted.
    pub fn read_hit_ratio(&self) -> Option<f64> {
        let hits = self.read_hits?;
        let total = hits + self.read_misses?;
        (total > 0).then(|| hits as f64 / total as f64)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "data", rename_all = "snake_case")]
pub enum Reply {
    Pool(PoolStatus),
    Volumes(Vec<VolumeInfo>),
    Volume(VolumeInfo),
    Done,
    Source { virtual_size: u64 },
    Imported(ImportResult),
    Synced(SyncResult),
    Digest { blake3: String },
    Target(TargetInfo),
    Sessions(Vec<Iqn>),
    Targets(Vec<TargetInfo>),
    Cache(CacheStatus),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    /// The peer is not an allowed user.
    Forbidden,
    /// The request did not parse or broke a rule.
    InvalidRequest,
    NotFound,
    /// The named object exists but its backend identity differs.
    OwnershipMismatch,
    /// A session is logged in, or the volume is open, exported, or in use by
    /// another helper operation.
    Busy,
    Exists,
    /// A source or destination outside the approved directories.
    PathNotAllowed,
    /// A backend command or kernel interface failed.
    Backend,
    /// The client went away mid-operation.
    Cancelled,
}

impl ErrorCode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Forbidden => "forbidden",
            Self::InvalidRequest => "invalid_request",
            Self::NotFound => "not_found",
            Self::OwnershipMismatch => "ownership_mismatch",
            Self::Busy => "busy",
            Self::Exists => "exists",
            Self::PathNotAllowed => "path_not_allowed",
            Self::Backend => "backend",
            Self::Cancelled => "cancelled",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Frame {
    Progress { done: u64, total: u64 },
    Ok { reply: Reply },
    Error { code: ErrorCode, message: String },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requests_round_trip_and_reject_unknown_fields() {
        let req = Request::VolumeCreate {
            name: VolumeName::parse("dsk-i-1").unwrap(),
            size_bytes: 4096,
        };
        let line = serde_json::to_string(&req).unwrap();
        assert_eq!(
            serde_json::to_string(&Request::PoolStatus {}).unwrap(),
            r#"{"op":"pool_status"}"#
        );
        assert_eq!(
            line,
            r#"{"op":"volume_create","name":"dsk-i-1","size_bytes":4096}"#
        );
        assert_eq!(serde_json::from_str::<Request>(&line).unwrap(), req);

        for bad in [
            r#"{"op":"volume_create","name":"dsk-i-1","size_bytes":4096,"extra":1}"#,
            r#"{"op":"volume_create","name":"root","size_bytes":4096}"#,
            r#"{"op":"shell","cmd":"rm -rf /"}"#,
            r#"{"op":"pool_status","x":1}"#,
            r#"{"op":"target_ensure","name":"dsk-t","volume":{"name":"dsk-v","uuid":"u"},"initiator":"iqn.2026-11.x:y","chap":{"user":"u","secret":"bad secret!!"}}"#,
        ] {
            assert!(serde_json::from_str::<Request>(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn luns_round_trip_and_are_checked() {
        let v = |n: &str| VolumeRef {
            name: VolumeName::parse(n).unwrap(),
            uuid: "u".into(),
        };
        let without: Request = serde_json::from_str(
            r#"{"op":"target_ensure","name":"dsk-t","volume":{"name":"dsk-v","uuid":"u"},"initiator":"iqn.2026-11.x:y","chap":{"user":"u","secret":"abcdefghijkl"}}"#,
        )
        .unwrap();
        assert!(matches!(&without, Request::TargetEnsure { luns, .. } if luns.is_empty()));
        assert!(!serde_json::to_string(&without).unwrap().contains("luns"));

        let lun0 = VolumeName::parse("dsk-v").unwrap();
        let ok = [
            LunMapping {
                lun: 1,
                volume: v("dsk-g-1"),
            },
            LunMapping {
                lun: 7,
                volume: v("dsk-g-2"),
            },
        ];
        assert!(check_luns(&lun0, &ok).is_ok());
        for bad in [
            vec![LunMapping {
                lun: 0,
                volume: v("dsk-g-1"),
            }],
            vec![LunMapping {
                lun: 8,
                volume: v("dsk-g-1"),
            }],
            vec![
                LunMapping {
                    lun: 1,
                    volume: v("dsk-g-1"),
                },
                LunMapping {
                    lun: 1,
                    volume: v("dsk-g-2"),
                },
            ],
            vec![
                LunMapping {
                    lun: 1,
                    volume: v("dsk-g-1"),
                },
                LunMapping {
                    lun: 2,
                    volume: v("dsk-g-1"),
                },
            ],
            vec![LunMapping {
                lun: 1,
                volume: v("dsk-v"),
            }],
        ] {
            assert!(check_luns(&lun0, &bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn layout_detection() {
        let mut disk = vec![0u8; 1024];
        assert_eq!(PartitionLayout::detect(&disk), PartitionLayout::None);
        disk[510] = 0x55;
        disk[511] = 0xAA;
        assert_eq!(PartitionLayout::detect(&disk), PartitionLayout::Mbr);
        disk[512..520].copy_from_slice(b"EFI PART");
        assert_eq!(PartitionLayout::detect(&disk), PartitionLayout::Gpt);
    }
}
