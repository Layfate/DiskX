//! LVM thin volumes in the one approved volume group and thin pool.
//!
//! Diskora-owned volumes are thin volumes in that pool whose name parses as a
//! [`VolumeName`] and that carry the `diskora` tag. Nothing else is listed,
//! changed or removed.

use diskora_storage::{PoolStatus, VolumeInfo, VolumeName};
use serde::Deserialize;

use crate::args;
use crate::cmd::run;
use crate::error::{HelperError, HelperResult};

pub const OWNER_TAG: &str = "diskora";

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
}
