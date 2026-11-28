//! LVM thin volumes in the one approved volume group and thin pool.
//!
//! Diskora-owned volumes are thin volumes in that pool whose name parses as a
//! [`VolumeName`] and that carry the `diskora` tag. Nothing else is listed,
//! changed or removed.

use diskora_storage::{CacheStatus, PoolStatus, VolumeInfo, VolumeName};
use serde::Deserialize;

use crate::args;
use crate::cmd::run;
use crate::error::{HelperError, HelperResult};

pub const OWNER_TAG: &str = "diskora";

const CACHE_FIELDS: &str = "lv_name,lv_size,segtype,cache_mode,cache_total_blocks,\
    cache_used_blocks,cache_dirty_blocks,cache_read_hits,cache_read_misses,\
    cache_write_hits,cache_write_misses";

pub struct Lvm {
    pub vg: String,
    pub pool: String,
}

#[derive(Debug, Deserialize)]
struct Report {
    report: Vec<ReportSection>,
}

#[derive(Debug, Deserialize)]
struct ReportSection {
    #[serde(default)]
    lv: Vec<LvRow>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct LvRow {
    lv_name: String,
    lv_uuid: String,
    lv_size: String,
    origin: String,
    pool_lv: String,
    lv_attr: String,
    lv_tags: String,
    data_percent: String,
    metadata_percent: String,
    segtype: String,
    cache_mode: String,
    cache_total_blocks: String,
    cache_used_blocks: String,
    cache_dirty_blocks: String,
    cache_read_hits: String,
    cache_read_misses: String,
    cache_write_hits: String,
    cache_write_misses: String,
}

fn parse_report(json: &str) -> HelperResult<Vec<LvRow>> {
    let report: Report = serde_json::from_str(json)
        .map_err(|e| HelperError::backend(format!("cannot parse lvs output: {e}")))?;
    Ok(report.report.into_iter().flat_map(|s| s.lv).collect())
}

fn num(field: &str, value: &str) -> HelperResult<u64> {
    value
        .trim()
        .parse()
        .map_err(|_| HelperError::backend(format!("lvs {field} {value:?} is not a number")))
}

fn percent(value: &str) -> f64 {
    value.trim().parse().unwrap_or(0.0)
}

fn opt_num(value: &str) -> Option<u64> {
    value.trim().parse().ok()
}

/// `[name]` (hidden) or `name`.
fn bare(name: &str) -> &str {
    name.trim_start_matches('[').trim_end_matches(']')
}

/// Cache state from an `lvs -a` report. When the pool's data is cached, the
/// pool or its `_tdata` sub-volume has segment type `cache`, and the cache
/// volume itself appears as `<name>_cvol`.
fn cache_from_rows(rows: &[LvRow], pool: &str, cache: Option<&str>) -> CacheStatus {
    let mut status = CacheStatus {
        configured: cache.is_some(),
        cache_volume: cache.map(str::to_owned),
        ..CacheStatus::default()
    };
    if let Some(name) = cache {
        let cvol = format!("{name}_cvol");
        status.size_bytes = rows
            .iter()
            .find(|r| bare(&r.lv_name) == name || bare(&r.lv_name) == cvol)
            .and_then(|r| opt_num(&r.lv_size));
    }
    let tdata = format!("{pool}_tdata");
    if let Some(r) = rows
        .iter()
        .find(|r| r.segtype == "cache" && (bare(&r.lv_name) == pool || bare(&r.lv_name) == tdata))
    {
        status.attached = true;
        status.mode = Some(r.cache_mode.trim().to_owned()).filter(|m| !m.is_empty());
        status.total_blocks = opt_num(&r.cache_total_blocks);
        status.used_blocks = opt_num(&r.cache_used_blocks);
        status.dirty_blocks = opt_num(&r.cache_dirty_blocks);
        status.read_hits = opt_num(&r.cache_read_hits);
        status.read_misses = opt_num(&r.cache_read_misses);
        status.write_hits = opt_num(&r.cache_write_hits);
        status.write_misses = opt_num(&r.cache_write_misses);
    }
    status
}

/// Volumes from an `lvs` report that Diskora owns in `pool`.
fn owned_rows(rows: Vec<LvRow>, pool: &str) -> HelperResult<Vec<VolumeInfo>> {
    let mut out = Vec::new();
    for row in rows {
        let Ok(name) = VolumeName::parse(&row.lv_name) else {
            continue;
        };
        if row.pool_lv != pool || !row.lv_tags.split(',').any(|t| t == OWNER_TAG) {
            continue;
        }
        let attr = row.lv_attr.as_bytes();
        out.push(VolumeInfo {
            name,
            uuid: row.lv_uuid,
            size_bytes: num("lv_size", &row.lv_size)?,
            origin: Some(row.origin).filter(|o| !o.is_empty()),
            read_only: attr.get(1) == Some(&b'r'),
            open: attr.get(5) == Some(&b'o'),
        });
    }
    Ok(out)
}

impl Lvm {
    fn qualified(&self, name: &str) -> String {
        format!("{}/{name}", self.vg)
    }

    pub fn pool_status(&self) -> HelperResult<PoolStatus> {
        let out = run(
            "lvm",
            args![
                "lvs",
                "--reportformat",
                "json",
                "--units",
                "b",
                "--nosuffix",
                "-o",
                "lv_name,lv_size,data_percent,metadata_percent",
                self.qualified(&self.pool)
            ],
        )?;
        let row = parse_report(&out)?.into_iter().next().ok_or_else(|| {
            HelperError::backend(format!(
                "thin pool {} not found",
                self.qualified(&self.pool)
            ))
        })?;
        Ok(PoolStatus {
            volume_group: self.vg.clone(),
            thin_pool: self.pool.clone(),
            size_bytes: num("lv_size", &row.lv_size)?,
            data_percent: percent(&row.data_percent),
            metadata_percent: percent(&row.metadata_percent),
        })
    }

    pub fn list(&self) -> HelperResult<Vec<VolumeInfo>> {
        let out = run(
            "lvm",
            args![
                "lvs",
                "--reportformat",
                "json",
                "--units",
                "b",
                "--nosuffix",
                "-o",
                "lv_name,lv_uuid,lv_size,origin,pool_lv,lv_attr,lv_tags",
                self.vg
            ],
        )?;
        owned_rows(parse_report(&out)?, &self.pool)
    }

    pub fn find(&self, name: &VolumeName) -> HelperResult<Option<VolumeInfo>> {
        Ok(self.list()?.into_iter().find(|v| &v.name == name))
    }

    fn exists_at_all(&self, name: &VolumeName) -> HelperResult<bool> {
        let out = run(
            "lvm",
            args!["lvs", "--reportformat", "json", "-o", "lv_name", self.vg],
        )?;
        Ok(parse_report(&out)?
            .iter()
            .any(|r| r.lv_name == name.as_str()))
    }

    pub fn create(&self, name: &VolumeName, size_bytes: u64) -> HelperResult<VolumeInfo> {
        if self.exists_at_all(name)? {
            return Err(HelperError::new(
                diskora_storage::ErrorCode::Exists,
                format!("{} exists", self.qualified(name.as_str())),
            ));
        }
        let sectors = size_bytes.div_ceil(512);
        run(
            "lvm",
            args![
                "lvcreate",
                "--yes",
                "--type",
                "thin",
                "--thinpool",
                self.pool,
                "--virtualsize",
                format!("{sectors}s"),
                "--name",
                name.as_str(),
                "--addtag",
                OWNER_TAG,
                self.vg
            ],
        )?;
        self.find(name)?
            .ok_or_else(|| HelperError::backend(format!("{name} missing after lvcreate")))
    }

    pub fn snapshot(&self, source: &VolumeName, name: &VolumeName) -> HelperResult<VolumeInfo> {
        if self.exists_at_all(name)? {
            return Err(HelperError::new(
                diskora_storage::ErrorCode::Exists,
                format!("{} exists", self.qualified(name.as_str())),
            ));
        }
        run(
            "lvm",
            args![
                "lvcreate",
                "--yes",
                "--snapshot",
                "--setactivationskip",
                "n",
                "--permission",
                "rw",
                "--name",
                name.as_str(),
                "--addtag",
                OWNER_TAG,
                self.qualified(source.as_str())
            ],
        )?;
        run(
            "lvm",
            args!["lvchange", "--activate", "y", self.qualified(name.as_str())],
        )?;
        self.find(name)?
            .ok_or_else(|| HelperError::backend(format!("{name} missing after snapshot")))
    }

    pub fn cache_status(&self, cache: Option<&str>) -> HelperResult<CacheStatus> {
        let out = run(
            "lvm",
            args![
                "lvs",
                "-a",
                "--reportformat",
                "json",
                "--units",
                "b",
                "--nosuffix",
                "-o",
                CACHE_FIELDS,
                self.vg
            ],
        )?;
        Ok(cache_from_rows(&parse_report(&out)?, &self.pool, cache))
    }

    /// Runs `lvconvert` on the pool, or on its data sub-volume when this LVM
    /// wants the cache placed there explicitly.
    fn convert_pool_data(&self, args: &[&str]) -> HelperResult<()> {
        let mut first_err = None;
        for target in [self.pool.clone(), format!("{}_tdata", self.pool)] {
            let qualified = self.qualified(&target);
            let mut argv: Vec<&std::ffi::OsStr> = args.iter().map(std::ffi::OsStr::new).collect();
            argv.push(std::ffi::OsStr::new(&qualified));
            match run("lvm", &argv) {
                Ok(_) => {
                    tracing::info!(target = %qualified, op = %args.join(" "), "pool data converted");
                    return Ok(());
                }
                Err(err) => {
                    tracing::warn!(target = %qualified, error = %err, "lvconvert refused");
                    first_err.get_or_insert(err);
                }
            }
        }
        Err(first_err.expect("tried at least once"))
    }

    /// Attaches `cache` in writethrough mode. Writeback is never used: the
    /// pool must hold every acknowledged write.
    pub fn cache_attach(&self, cache: &str) -> HelperResult<()> {
        let cachevol = self.qualified(cache);
        self.convert_pool_data(&[
            "lvconvert",
            "--yes",
            "--type",
            "cache",
            "--cachevol",
            &cachevol,
            "--cachemode",
            "writethrough",
        ])
    }

    /// Detaches the cache and keeps its volume.
    pub fn cache_detach(&self) -> HelperResult<()> {
        self.convert_pool_data(&["lvconvert", "--yes", "--splitcache"])
    }

    pub fn protect(&self, name: &VolumeName) -> HelperResult<()> {
        run(
            "lvm",
            args![
                "lvchange",
                "--permission",
                "r",
                self.qualified(name.as_str())
            ],
        )?;
        Ok(())
    }

    pub fn remove(&self, name: &VolumeName) -> HelperResult<()> {
        run(
            "lvm",
            args!["lvremove", "--yes", self.qualified(name.as_str())],
        )?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_lvs_and_keeps_only_owned_thin_volumes() {
        let json = r#"{
          "report": [{"lv": [
            {"lv_name":"pool","lv_uuid":"P","lv_size":"1073741824","origin":"","pool_lv":"","lv_attr":"twi-aotz--","lv_tags":""},
            {"lv_name":"dsk-i-1","lv_uuid":"U1","lv_size":"16777216","origin":"","pool_lv":"pool","lv_attr":"Vri-a-tz--","lv_tags":"diskora"},
            {"lv_name":"dsk-s-1","lv_uuid":"U2","lv_size":"16777216","origin":"dsk-i-1","pool_lv":"pool","lv_attr":"Vwi-aotz--","lv_tags":"diskora,other"},
            {"lv_name":"dsk-x","lv_uuid":"U3","lv_size":"4096","origin":"","pool_lv":"pool","lv_attr":"Vwi-a-tz--","lv_tags":""},
            {"lv_name":"dsk-y","lv_uuid":"U4","lv_size":"4096","origin":"","pool_lv":"otherpool","lv_attr":"Vwi-a-tz--","lv_tags":"diskora"},
            {"lv_name":"home","lv_uuid":"U5","lv_size":"4096","origin":"","pool_lv":"pool","lv_attr":"Vwi-a-tz--","lv_tags":"diskora"}
          ]}]
        }"#;
        let vols = owned_rows(parse_report(json).unwrap(), "pool").unwrap();
        assert_eq!(vols.len(), 2);
        assert_eq!(vols[0].name.as_str(), "dsk-i-1");
        assert!(vols[0].read_only && !vols[0].open);
        assert_eq!(vols[1].origin.as_deref(), Some("dsk-i-1"));
        assert!(!vols[1].read_only && vols[1].open);
    }

    #[test]
    fn reads_cache_state_from_hidden_volumes() {
        let detached = r#"{"report": [{"lv": [
            {"lv_name":"pool","lv_size":"4294967296","segtype":"thin-pool"},
            {"lv_name":"[pool_tdata]","lv_size":"4294967296","segtype":"linear"},
            {"lv_name":"nvme","lv_size":"268435456","segtype":"linear"}
        ]}]}"#;
        let s = cache_from_rows(&parse_report(detached).unwrap(), "pool", Some("nvme"));
        assert!(s.configured && !s.attached);
        assert_eq!(s.size_bytes, Some(268_435_456));
        assert_eq!(s.read_hit_ratio(), None);

        let attached = r#"{"report": [{"lv": [
            {"lv_name":"pool","lv_size":"4294967296","segtype":"thin-pool"},
            {"lv_name":"[pool_tdata]","lv_size":"4294967296","segtype":"cache",
             "cache_mode":"writethrough","cache_total_blocks":"4096","cache_used_blocks":"120",
             "cache_dirty_blocks":"0","cache_read_hits":"300","cache_read_misses":"100",
             "cache_write_hits":"5","cache_write_misses":"7"},
            {"lv_name":"[pool_tdata_corig]","lv_size":"4294967296","segtype":"linear"},
            {"lv_name":"[nvme_cvol]","lv_size":"268435456","segtype":"linear"}
        ]}]}"#;
        let s = cache_from_rows(&parse_report(attached).unwrap(), "pool", Some("nvme"));
        assert!(s.attached);
        assert_eq!(s.mode.as_deref(), Some("writethrough"));
        assert_eq!(s.size_bytes, Some(268_435_456));
        assert_eq!((s.used_blocks, s.dirty_blocks), (Some(120), Some(0)));
        assert_eq!(s.read_hit_ratio(), Some(0.75));

        let unconfigured = cache_from_rows(&parse_report(detached).unwrap(), "pool", None);
        assert!(!unconfigured.configured && unconfigured.size_bytes.is_none());
    }
}
