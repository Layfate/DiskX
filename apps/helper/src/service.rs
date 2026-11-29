//! Request dispatch, ownership checks, and locking.
//!
//! Metadata changes (LVM and LIO object creation and removal) run one at a
//! time under one lock. Data operations (import, digest, export, WIM) can run
//! for minutes, so they do not hold that lock; instead they claim their volume,
//! and any metadata operation on a claimed volume answers `busy`.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard};

use diskora_storage::{
    check_luns, ErrorCode, Reply, Request, TargetName, VolumeInfo, VolumeName, VolumeRef,
};

use crate::config::HelperConfig;
use crate::data;
use crate::error::{HelperError, HelperResult, Progress};
use crate::lio::{ExtraLun, Lio};
use crate::lvm::Lvm;
use crate::paths;

pub struct Service {
    config: HelperConfig,
    lvm: Lvm,
    lio: Lio,
    metadata: Mutex<()>,
    claimed: Mutex<HashSet<VolumeName>>,
}

/// Releases a volume claim when dropped.
struct Claim<'a> {
    service: &'a Service,
    name: VolumeName,
}

impl Drop for Claim<'_> {
    fn drop(&mut self) {
        lock(&self.service.claimed).remove(&self.name);
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl Service {
    pub fn new(config: HelperConfig) -> Self {
        let lvm = Lvm {
            vg: config.volume_group.clone(),
            pool: config.thin_pool.clone(),
        };
        let lio = Lio {
            root: config.configfs.clone(),
            prefix: config.iqn_prefix.clone(),
            portal: config.portal,
        };
        Self {
            config,
            lvm,
            lio,
            metadata: Mutex::new(()),
            claimed: Mutex::new(HashSet::new()),
        }
    }

    pub fn config(&self) -> &HelperConfig {
        &self.config
    }

    /// Checks that the pool and configfs are usable; run at startup.
    pub fn probe(&self) -> HelperResult<()> {
        self.lvm.pool_status()?;
        self.lio.ensure_fabric()
    }

    fn claim(&self, name: &VolumeName) -> HelperResult<Claim<'_>> {
        let mut claimed = lock(&self.claimed);
        if !claimed.insert(name.clone()) {
            return Err(HelperError::busy(format!(
                "{name} is in use by another operation"
            )));
        }
        Ok(Claim {
            service: self,
            name: name.clone(),
        })
    }

    fn not_claimed(&self, name: &VolumeName) -> HelperResult<()> {
        if lock(&self.claimed).contains(name) {
            return Err(HelperError::busy(format!(
                "{name} is in use by another operation"
            )));
        }
        Ok(())
    }

    /// The owned volume `r` names, after checking its UUID.
    fn owned(&self, r: &VolumeRef) -> HelperResult<VolumeInfo> {
        let v = self
            .lvm
            .find(&r.name)?
            .ok_or_else(|| HelperError::not_found(format!("volume {} not found", r.name)))?;
        if v.uuid != r.uuid {
            return Err(HelperError::new(
                ErrorCode::OwnershipMismatch,
                format!("{} has uuid {}, expected {}", r.name, v.uuid, r.uuid),
            ));
        }
        Ok(v)
    }

    fn cache_status(&self) -> HelperResult<diskora_storage::CacheStatus> {
        self.lvm.cache_status(self.config.cache_volume.as_deref())
    }

    fn device(&self, name: &VolumeName) -> PathBuf {
        self.config.device_path(name.as_str())
    }

    fn exported(&self, name: &VolumeName) -> bool {
        let dev = self.device(name).to_string_lossy().into_owned();
        self.lio.exported_devices().contains(&dev)
    }

    fn writable(&self, r: &VolumeRef) -> HelperResult<VolumeInfo> {
        let v = self.owned(r)?;
        if v.read_only {
            return Err(HelperError::invalid(format!("{} is read-only", r.name)));
        }
        if v.open || self.exported(&r.name) {
            return Err(HelperError::busy(format!("{} is open or exported", r.name)));
        }
        Ok(v)
    }

    pub fn handle(&self, request: Request, progress: Progress<'_>) -> HelperResult<Reply> {
        match request {
            Request::PoolStatus {} => Ok(Reply::Pool(self.lvm.pool_status()?)),
            Request::VolumeList {} => Ok(Reply::Volumes(self.lvm.list()?)),
            Request::VolumeCreate { name, size_bytes } => {
                if size_bytes == 0 || size_bytes > self.config.max_volume_bytes {
                    return Err(HelperError::invalid(format!(
                        "size must be 1..={} bytes",
                        self.config.max_volume_bytes
                    )));
                }
                let _m = lock(&self.metadata);
                Ok(Reply::Volume(self.lvm.create(&name, size_bytes)?))
            }
            Request::VolumeSnapshot { source, name } => {
                let _m = lock(&self.metadata);
                self.not_claimed(&source.name)?;
                self.owned(&source)?;
                Ok(Reply::Volume(self.lvm.snapshot(&source.name, &name)?))
            }
            Request::VolumeProtect { volume } => {
                let _m = lock(&self.metadata);
                self.not_claimed(&volume.name)?;
                let v = self.owned(&volume)?;
                if self.exported(&volume.name) {
                    return Err(HelperError::busy(format!("{} is exported", volume.name)));
                }
                if !v.read_only {
                    self.lvm.protect(&volume.name)?;
                }
                Ok(Reply::Done)
            }
            Request::VolumeRemove { volume } => {
                let _m = lock(&self.metadata);
                self.not_claimed(&volume.name)?;
                let v = self.owned(&volume)?;
                if v.open || self.exported(&volume.name) {
                    return Err(HelperError::busy(format!(
                        "{} is open or exported",
                        volume.name
                    )));
                }
                self.lvm.remove(&volume.name)?;
                Ok(Reply::Done)
            }
            Request::SourceInspect { path, format } => {
                let (real, file) = paths::open_import(&path, &self.config.import_dirs)?;
                Ok(Reply::Source {
                    virtual_size: data::inspect(&real, &file, format)?,
                })
            }
            Request::VolumeImport {
                volume,
                path,
                format,
            } => {
                let (real, file) = paths::open_import(&path, &self.config.import_dirs)?;
                let _claim = {
                    let _m = lock(&self.metadata);
                    self.writable(&volume)?;
                    self.claim(&volume.name)?
                };
                Ok(Reply::Imported(data::import(
                    &real,
                    file,
                    format,
                    &self.device(&volume.name),
                    progress,
                )?))
            }
            Request::VolumeSync { volume, path } => {
                let (real, file) = paths::open_import(&path, &self.config.import_dirs)?;
                let _claim = {
                    let _m = lock(&self.metadata);
                    self.writable(&volume)?;
                    self.claim(&volume.name)?
                };
                Ok(Reply::Synced(data::sync(
                    &real,
                    file,
                    &self.device(&volume.name),
                    progress,
                )?))
            }
            Request::WimDeploy {
                volume,
                path,
                index,
            } => {
                let (real, file) = paths::open_import(&path, &self.config.import_dirs)?;
                let _claim = {
                    let _m = lock(&self.metadata);
                    self.writable(&volume)?;
                    self.claim(&volume.name)?
                };
                Ok(Reply::Imported(data::wim_deploy(
                    &real,
                    file,
                    index,
                    &self.device(&volume.name),
                    progress,
                )?))
            }
            Request::VolumeDigest { volume, length } => {
                let _claim = {
                    let _m = lock(&self.metadata);
                    self.owned(&volume)?;
                    self.claim(&volume.name)?
                };
                Ok(Reply::Digest {
                    blake3: data::digest(&self.device(&volume.name), length, progress)?,
                })
            }
            Request::VolumeExport {
                volume,
                length,
                path,
            } => {
                let _claim = {
                    let _m = lock(&self.metadata);
                    self.owned(&volume)?;
                    self.claim(&volume.name)?
                };
                let (real, file) = paths::create_export(&path, &self.config.export_dirs)?;
                // Readable by the server's group (0640, whatever the umask),
                // so backups can be verified and restored without root.
                #[cfg(unix)]
                if let Some(gid) = self.config.socket_gid {
                    use std::os::unix::fs::PermissionsExt;
                    std::os::unix::fs::fchown(&file, None, Some(gid))
                        .and_then(|()| file.set_permissions(std::fs::Permissions::from_mode(0o640)))
                        .map_err(|e| crate::error::HelperError::io(real.display(), &e))?;
                }
                Ok(Reply::Digest {
                    blake3: data::export(
                        &self.device(&volume.name),
                        length,
                        &real,
                        file,
                        progress,
                    )?,
                })
            }
            Request::TargetEnsure {
                name,
                volume,
                initiator,
                chap,
                luns,
            } => {
                check_luns(&volume.name, &luns).map_err(HelperError::invalid)?;
                let _m = lock(&self.metadata);
                let exportable = |r: &VolumeRef| -> HelperResult<String> {
                    self.not_claimed(&r.name)?;
                    let v = self.owned(r)?;
                    if v.read_only {
                        return Err(HelperError::invalid(format!(
                            "{} is read-only; protected bases are never exported",
                            r.name
                        )));
                    }
                    Ok(v.uuid.chars().filter(char::is_ascii_alphanumeric).collect())
                };
                let serial = exportable(&volume)?;
                let mut extra = Vec::with_capacity(luns.len());
                for m in &luns {
                    extra.push(ExtraLun {
                        lun: m.lun,
                        backstore: TargetName::parse(m.volume.name.as_str())
                            .map_err(|e| HelperError::invalid(e.to_string()))?,
                        device: self.device(&m.volume.name),
                        serial: exportable(&m.volume)?,
                    });
                }
                // One export per volume, at any LUN.
                for other in self.lio.list()? {
                    if other.name == name {
                        continue;
                    }
                    let theirs: Vec<&VolumeName> = other
                        .volume
                        .iter()
                        .chain(other.luns.iter().filter_map(|l| l.volume.as_ref()))
                        .collect();
                    for mine in
                        std::iter::once(&volume.name).chain(luns.iter().map(|m| &m.volume.name))
                    {
                        if theirs.contains(&mine) {
                            return Err(HelperError::busy(format!(
                                "{mine} is already exported by {}",
                                other.name
                            )));
                        }
                    }
                }
                let dev = self.device(&volume.name);
                Ok(Reply::Target(
                    self.lio
                        .ensure(&name, &dev, &serial, &initiator, &chap, &extra)?,
                ))
            }
            Request::TargetRemove { name } => {
                let _m = lock(&self.metadata);
                self.lio.remove(&name)?;
                Ok(Reply::Done)
            }
            Request::TargetSessions { name } => Ok(Reply::Sessions(self.lio.sessions(&name)?)),
            Request::CacheStatus {} => Ok(Reply::Cache(self.cache_status()?)),
            Request::CacheAttach {} => {
                let cache = self.config.cache_volume.as_deref().ok_or_else(|| {
                    HelperError::invalid("no cache_volume is configured in helper.toml")
                })?;
                let _m = lock(&self.metadata);
                let status = self.cache_status()?;
                if status.attached {
                    if status.mode.as_deref() != Some("writethrough") {
                        return Err(HelperError::new(
                            ErrorCode::Exists,
                            format!(
                                "a cache in {} mode is already attached; Diskora only uses writethrough",
                                status.mode.as_deref().unwrap_or("unknown")
                            ),
                        ));
                    }
                    return Ok(Reply::Cache(status));
                }
                if status.size_bytes.is_none() {
                    return Err(HelperError::not_found(format!(
                        "cache volume {}/{cache} does not exist",
                        self.config.volume_group
                    )));
                }
                self.lvm.cache_attach(cache)?;
                Ok(Reply::Cache(self.cache_status()?))
            }
            Request::CacheDetach {} => {
                let _m = lock(&self.metadata);
                if self.cache_status()?.attached {
                    self.lvm.cache_detach()?;
                }
                Ok(Reply::Cache(self.cache_status()?))
            }
            Request::TargetList {} => Ok(Reply::Targets(self.lio.list()?)),
        }
    }
}
