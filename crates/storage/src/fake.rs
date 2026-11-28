//! In-memory storage backend for tests.
//!
//! It enforces the same rules the helper does: ownership checks by UUID,
//! read-only bases, no removal of exported volumes, and verified detach that
//! answers `busy` while a session is logged in. Volumes hold real bytes, so
//! digests, isolation and "base unchanged" can be asserted.

use std::collections::{BTreeMap, VecDeque};
use std::path::PathBuf;
use std::sync::Mutex;

use crate::names::{ChapCredentials, Iqn, IqnPrefix, TargetName, VolumeName};
use crate::protocol::{
    check_luns, CacheStatus, ErrorCode, ImportResult, LunInfo, PartitionLayout, PoolStatus, Reply,
    Request, SourceFormat, SyncResult, TargetInfo, VolumeInfo, VolumeRef,
};
use crate::{blake3_hex, BoxFuture, CallOptions, Storage, StorageError};

#[derive(Debug, Clone)]
struct FakeVolume {
    uuid: String,
    data: Vec<u8>,
    origin: Option<String>,
    read_only: bool,
}

#[derive(Debug, Clone)]
struct FakeTarget {
    volume: VolumeName,
    /// LUNs 1 and up.
    luns: BTreeMap<u8, VolumeName>,
    initiator: Iqn,
    chap: ChapCredentials,
    logged_in: bool,
}

#[derive(Debug)]
struct State {
    volumes: BTreeMap<VolumeName, FakeVolume>,
    targets: BTreeMap<TargetName, FakeTarget>,
    data_percent: f64,
    metadata_percent: f64,
    failures: VecDeque<(&'static str, ErrorCode)>,
    calls: Vec<&'static str>,
    next_uuid: u64,
    available: bool,
    cache: CacheStatus,
}

pub struct FakeStorage {
    state: Mutex<State>,
    iqn_prefix: IqnPrefix,
    portal: String,
    pool_size: u64,
}

impl Default for FakeStorage {
    fn default() -> Self {
        Self::new()
    }
}

impl FakeStorage {
    pub const POOL_SIZE: u64 = 64 * 1024 * 1024 * 1024;

    pub fn new() -> Self {
        Self {
            state: Mutex::new(State {
                volumes: BTreeMap::new(),
                targets: BTreeMap::new(),
                data_percent: 1.0,
                metadata_percent: 1.0,
                failures: VecDeque::new(),
                calls: Vec::new(),
                next_uuid: 1,
                available: true,
                cache: CacheStatus {
                    configured: true,
                    cache_volume: Some("cache".into()),
                    size_bytes: Some(1 << 30),
                    ..CacheStatus::default()
                },
            }),
            iqn_prefix: IqnPrefix::parse("iqn.2026-11.invalid.diskora").expect("valid"),
            portal: "192.0.2.10:3260".to_owned(),
            pool_size: Self::POOL_SIZE,
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The next call to `op` fails with `code` instead of running.
    pub fn fail_next(&self, op: &'static str, code: ErrorCode) {
        self.lock().failures.push_back((op, code));
    }

    /// While false, every call fails as if the helper socket were gone.
    pub fn set_available(&self, available: bool) {
        self.lock().available = available;
    }

    pub fn set_usage(&self, data_percent: f64, metadata_percent: f64) {
        let mut s = self.lock();
        s.data_percent = data_percent;
        s.metadata_percent = metadata_percent;
    }

    /// Sets read counters on an attached cache; `configured` false makes
    /// attach fail as with no cache volume in the helper's configuration.
    pub fn set_cache(&self, configured: bool, read_hits: u64, read_misses: u64) {
        let mut s = self.lock();
        s.cache.configured = configured;
        if s.cache.attached {
            s.cache.read_hits = Some(read_hits);
            s.cache.read_misses = Some(read_misses);
        }
    }

    /// Ops called so far, in order.
    pub fn calls(&self) -> Vec<&'static str> {
        self.lock().calls.clone()
    }

    pub fn set_logged_in(&self, target: &TargetName, logged_in: bool) {
        if let Some(t) = self.lock().targets.get_mut(target) {
            t.logged_in = logged_in;
        }
    }

    pub fn targets(&self) -> Vec<TargetInfo> {
        let s = self.lock();
        s.targets
            .iter()
            .map(|(n, t)| self.target_info(n, t))
            .collect()
    }

    /// The target exporting `volume` (at any LUN), if any.
    pub fn target_for(&self, volume: &VolumeName) -> Option<TargetName> {
        self.lock()
            .targets
            .iter()
            .find(|(_, t)| t.exports(volume))
            .map(|(n, _)| n.clone())
    }

    /// The volumes `target` exports at LUNs 1 and up.
    pub fn luns_of(&self, target: &TargetName) -> BTreeMap<u8, VolumeName> {
        self.lock()
            .targets
            .get(target)
            .map(|t| t.luns.clone())
            .unwrap_or_default()
    }

    /// CHAP credentials configured for `target`.
    pub fn chap_of(&self, target: &TargetName) -> Option<ChapCredentials> {
        self.lock().targets.get(target).map(|t| t.chap.clone())
    }

    pub fn volume_names(&self) -> Vec<VolumeName> {
        self.lock().volumes.keys().cloned().collect()
    }

    pub fn volume_bytes(&self, name: &VolumeName) -> Option<Vec<u8>> {
        self.lock().volumes.get(name).map(|v| v.data.clone())
    }

    /// A write from the client side, through the export of `volume`.
    pub fn guest_write(
        &self,
        name: &VolumeName,
        offset: usize,
        bytes: &[u8],
    ) -> Result<(), String> {
        let mut s = self.lock();
        if !s.targets.values().any(|t| t.exports(name) && t.logged_in) {
            return Err(format!("{name} is not attached"));
        }
        let v = s.volumes.get_mut(name).ok_or("no such volume")?;
        if v.read_only {
            return Err("read-only".into());
        }
        let end = offset + bytes.len();
        if end > v.data.len() {
            return Err("write past end".into());
        }
        v.data[offset..end].copy_from_slice(bytes);
        Ok(())
    }

    fn target_info(&self, name: &TargetName, t: &FakeTarget) -> TargetInfo {
        TargetInfo {
            name: name.clone(),
            iqn: Iqn::with_suffix(&self.iqn_prefix, name.as_str()).expect("valid"),
            volume: Some(t.volume.clone()),
            luns: t
                .luns
                .iter()
                .map(|(lun, v)| LunInfo {
                    lun: *lun,
                    volume: Some(v.clone()),
                })
                .collect(),
            initiators: vec![t.initiator.clone()],
            logged_in: if t.logged_in {
                vec![t.initiator.clone()]
            } else {
                Vec::new()
            },
            enabled: true,
            portal: self.portal.clone(),
        }
    }

    fn handle(
        &self,
        request: Request,
        options: &CallOptions,
    ) -> Result<Reply, (ErrorCode, String)> {
        let mut s = self.lock();
        let op = request.op();
        s.calls.push(op);
        if let Some(pos) = s.failures.iter().position(|(o, _)| *o == op) {
            let (_, code) = s.failures.remove(pos).expect("present");
            return Err((code, format!("injected failure of {op}")));
        }
        match request {
            Request::PoolStatus {} => Ok(Reply::Pool(PoolStatus {
                volume_group: "fake".into(),
                thin_pool: "pool".into(),
                size_bytes: self.pool_size,
                data_percent: s.data_percent,
                metadata_percent: s.metadata_percent,
            })),
            Request::VolumeList {} => Ok(Reply::Volumes(
                s.volumes
                    .iter()
                    .map(|(n, v)| info(n, v, is_exported(&s, n)))
                    .collect(),
            )),
            Request::VolumeCreate { name, size_bytes } => {
                if s.volumes.contains_key(&name) {
                    return Err((ErrorCode::Exists, format!("{name} exists")));
                }
                let uuid = next_uuid(&mut s);
                let v = FakeVolume {
                    uuid,
                    data: vec![0; usize::try_from(size_bytes).map_err(|_| bad("too large"))?],
                    origin: None,
                    read_only: false,
                };
                let out = info(&name, &v, false);
                s.volumes.insert(name, v);
                Ok(Reply::Volume(out))
            }
            Request::VolumeSnapshot { source, name } => {
                let src = owned(&s, &source)?.clone();
                if s.volumes.contains_key(&name) {
                    return Err((ErrorCode::Exists, format!("{name} exists")));
                }
                let v = FakeVolume {
                    uuid: next_uuid(&mut s),
                    data: src.data,
                    origin: Some(source.name.to_string()),
                    read_only: false,
                };
                let out = info(&name, &v, false);
                s.volumes.insert(name, v);
                Ok(Reply::Volume(out))
            }
            Request::VolumeProtect { volume } => {
                owned(&s, &volume)?;
                s.volumes.get_mut(&volume.name).expect("checked").read_only = true;
                Ok(Reply::Done)
            }
            Request::VolumeRemove { volume } => {
                owned(&s, &volume)?;
                if is_exported(&s, &volume.name) {
                    return Err((ErrorCode::Busy, format!("{} is exported", volume.name)));
                }
                s.volumes.remove(&volume.name);
                Ok(Reply::Done)
            }
            Request::SourceInspect { path, format: _ } => {
                let len = std::fs::metadata(&path)
                    .map_err(|e| (ErrorCode::NotFound, e.to_string()))?
                    .len();
                Ok(Reply::Source { virtual_size: len })
            }
            Request::VolumeImport {
                volume,
                path,
                format,
            } => {
                let bytes = read_source(&path, format)?;
                drop(s);
                options.report(0, bytes.len() as u64);
                if options.cancelled() {
                    return Err((ErrorCode::Cancelled, "cancelled".into()));
                }
                options.report(bytes.len() as u64, bytes.len() as u64);
                let mut s = self.lock();
                let v = owned_mut(&mut s, &volume)?;
                if v.read_only {
                    return Err((ErrorCode::Busy, "volume is read-only".into()));
                }
                if bytes.len() > v.data.len() {
                    return Err(bad("source is larger than the volume"));
                }
                v.data.fill(0);
                v.data[..bytes.len()].copy_from_slice(&bytes);
                Ok(Reply::Imported(ImportResult {
                    virtual_size: bytes.len() as u64,
                    blake3: blake3_hex(&bytes),
                    layout: PartitionLayout::detect(&bytes),
                }))
            }
            Request::VolumeSync { volume, path } => {
                let bytes = read_source(&path, SourceFormat::Raw)?;
                if is_exported(&s, &volume.name) {
                    return Err((ErrorCode::Busy, format!("{} is exported", volume.name)));
                }
                let v = owned_mut(&mut s, &volume)?;
                if v.read_only {
                    return Err(bad("volume is read-only"));
                }
                if bytes.len() != v.data.len() {
                    return Err(bad("an update source must be exactly the volume's size"));
                }
                if options.cancelled() {
                    return Err((ErrorCode::Cancelled, "cancelled".into()));
                }
                let mut written = 0u64;
                for (old, new) in v.data.chunks_mut(SYNC_BLOCK).zip(bytes.chunks(SYNC_BLOCK)) {
                    if old != new {
                        old.copy_from_slice(new);
                        written += new.len() as u64;
                    }
                }
                options.report(bytes.len() as u64, bytes.len() as u64);
                Ok(Reply::Synced(SyncResult {
                    virtual_size: bytes.len() as u64,
                    blake3: blake3_hex(&bytes),
                    layout: PartitionLayout::detect(&bytes),
                    compared_bytes: bytes.len() as u64,
                    written_bytes: written,
                }))
            }
            Request::WimDeploy {
                volume,
                path,
                index,
            } => {
                let wim = read_source(&path, SourceFormat::Raw)?;
                let v = owned_mut(&mut s, &volume)?;
                if index == 0 {
                    return Err(bad("WIM image indexes start at 1"));
                }
                v.data.fill(0);
                // A GPT signature plus the WIM bytes stand in for the deployed disk.
                v.data[510] = 0x55;
                v.data[511] = 0xAA;
                v.data[512..520].copy_from_slice(b"EFI PART");
                let end = (1024 + wim.len()).min(v.data.len());
                v.data[1024..end].copy_from_slice(&wim[..end - 1024]);
                Ok(Reply::Imported(ImportResult {
                    virtual_size: v.data.len() as u64,
                    blake3: blake3_hex(&v.data),
                    layout: PartitionLayout::Gpt,
                }))
            }
            Request::VolumeDigest { volume, length } => {
                let v = owned(&s, &volume)?;
                let len = usize::try_from(length).map_err(|_| bad("length"))?;
                if len > v.data.len() {
                    return Err(bad("length exceeds the volume"));
                }
                Ok(Reply::Digest {
                    blake3: blake3_hex(&v.data[..len]),
                })
            }
            Request::VolumeExport {
                volume,
                length,
                path,
            } => {
                let v = owned(&s, &volume)?;
                let len = usize::try_from(length).map_err(|_| bad("length"))?;
                if len > v.data.len() {
                    return Err(bad("length exceeds the volume"));
                }
                let bytes = v.data[..len].to_vec();
                drop(s);
                use std::io::Write;
                let mut f = std::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&path)
                    .map_err(|e| (ErrorCode::Exists, e.to_string()))?;
                f.write_all(&bytes)
                    .map_err(|e| (ErrorCode::Backend, e.to_string()))?;
                Ok(Reply::Digest {
                    blake3: blake3_hex(&bytes),
                })
            }
            Request::TargetEnsure {
                name,
                volume,
                initiator,
                chap,
                luns,
            } => {
                owned(&s, &volume)?;
                check_luns(&volume.name, &luns).map_err(|e| bad(&e))?;
                let mut wanted = BTreeMap::new();
                for m in &luns {
                    if owned(&s, &m.volume)?.read_only {
                        return Err(bad("protected volumes are never exported"));
                    }
                    wanted.insert(m.lun, m.volume.name.clone());
                }
                for exported in std::iter::once(&volume.name).chain(wanted.values()) {
                    if let Some((other, _)) = s
                        .targets
                        .iter()
                        .find(|(n, t)| t.exports(exported) && **n != name)
                    {
                        return Err((
                            ErrorCode::Busy,
                            format!("{exported} is exported by {other}"),
                        ));
                    }
                }
                match s.targets.get_mut(&name) {
                    Some(t) if t.volume != volume.name => {
                        return Err((ErrorCode::Exists, format!("{name} exports another volume")))
                    }
                    Some(t) => {
                        let removes = t.luns.iter().any(|(lun, v)| wanted.get(lun) != Some(v));
                        if removes && t.logged_in {
                            return Err((
                                ErrorCode::Busy,
                                format!("{} is logged in to {name}", t.initiator),
                            ));
                        }
                        t.initiator = initiator;
                        t.chap = chap;
                        t.luns = wanted;
                    }
                    None => {
                        s.targets.insert(
                            name.clone(),
                            FakeTarget {
                                volume: volume.name,
                                luns: wanted,
                                initiator,
                                chap,
                                logged_in: false,
                            },
                        );
                    }
                }
                let t = s.targets.get(&name).expect("inserted").clone();
                Ok(Reply::Target(self.target_info(&name, &t)))
            }
            Request::TargetRemove { name } => {
                let t = s
                    .targets
                    .get(&name)
                    .ok_or((ErrorCode::NotFound, format!("{name} not found")))?;
                if t.logged_in {
                    return Err((ErrorCode::Busy, format!("{} is logged in", t.initiator)));
                }
                s.targets.remove(&name);
                Ok(Reply::Done)
            }
            Request::TargetSessions { name } => {
                let t = s
                    .targets
                    .get(&name)
                    .ok_or((ErrorCode::NotFound, format!("{name} not found")))?;
                Ok(Reply::Sessions(if t.logged_in {
                    vec![t.initiator.clone()]
                } else {
                    Vec::new()
                }))
            }
            Request::CacheStatus {} => Ok(Reply::Cache(s.cache.clone())),
            Request::CacheAttach {} => {
                if !s.cache.configured {
                    return Err(bad("no cache_volume is configured"));
                }
                if !s.cache.attached {
                    let c = &mut s.cache;
                    c.attached = true;
                    c.mode = Some("writethrough".into());
                    c.total_blocks = Some(16384);
                    for v in [
                        &mut c.used_blocks,
                        &mut c.dirty_blocks,
                        &mut c.read_hits,
                        &mut c.read_misses,
                        &mut c.write_hits,
                        &mut c.write_misses,
                    ] {
                        *v = Some(0);
                    }
                }
                Ok(Reply::Cache(s.cache.clone()))
            }
            Request::CacheDetach {} => {
                let configured = s.cache.configured;
                s.cache = CacheStatus {
                    configured,
                    cache_volume: Some("cache".into()),
                    size_bytes: Some(1 << 30),
                    ..CacheStatus::default()
                };
                Ok(Reply::Cache(s.cache.clone()))
            }
            Request::TargetList {} => Ok(Reply::Targets(
                s.targets
                    .iter()
                    .map(|(n, t)| self.target_info(n, t))
                    .collect(),
            )),
        }
    }
}

fn bad(msg: &str) -> (ErrorCode, String) {
    (ErrorCode::InvalidRequest, msg.to_owned())
}

fn next_uuid(s: &mut State) -> String {
    let n = s.next_uuid;
    s.next_uuid += 1;
    format!("fake-uuid-{n:06}")
}

fn info(name: &VolumeName, v: &FakeVolume, open: bool) -> VolumeInfo {
    VolumeInfo {
        name: name.clone(),
        uuid: v.uuid.clone(),
        size_bytes: v.data.len() as u64,
        origin: v.origin.clone(),
        read_only: v.read_only,
        open,
    }
}

fn is_exported(s: &State, name: &VolumeName) -> bool {
    s.targets.values().any(|t| t.exports(name))
}

/// Comparison granularity of an incremental sync (the helper's as well).
const SYNC_BLOCK: usize = 64 * 1024;

impl FakeTarget {
    fn exports(&self, name: &VolumeName) -> bool {
        &self.volume == name || self.luns.values().any(|v| v == name)
    }
}

fn owned<'a>(s: &'a State, r: &VolumeRef) -> Result<&'a FakeVolume, (ErrorCode, String)> {
    let v = s
        .volumes
        .get(&r.name)
        .ok_or((ErrorCode::NotFound, format!("{} not found", r.name)))?;
    if v.uuid != r.uuid {
        return Err((
            ErrorCode::OwnershipMismatch,
            format!("{} has uuid {}, expected {}", r.name, v.uuid, r.uuid),
        ));
    }
    Ok(v)
}

fn owned_mut<'a>(
    s: &'a mut State,
    r: &VolumeRef,
) -> Result<&'a mut FakeVolume, (ErrorCode, String)> {
    owned(s, r)?;
    Ok(s.volumes.get_mut(&r.name).expect("checked"))
}

fn read_source(path: &PathBuf, _format: SourceFormat) -> Result<Vec<u8>, (ErrorCode, String)> {
    std::fs::read(path).map_err(|e| (ErrorCode::NotFound, format!("{}: {e}", path.display())))
}

impl Storage for FakeStorage {
    fn call(
        &self,
        request: Request,
        options: CallOptions,
    ) -> BoxFuture<'_, Result<Reply, StorageError>> {
        Box::pin(async move {
            if !self.lock().available {
                return Err(StorageError::Unavailable("fake helper is down".into()));
            }
            let op = request.op();
            self.handle(request, &options)
                .map_err(|(code, message)| match code {
                    ErrorCode::Cancelled => StorageError::Cancelled,
                    code => StorageError::Remote { op, code, message },
                })
        })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::StorageClient;

    fn vol(name: &str) -> VolumeName {
        VolumeName::parse(name).unwrap()
    }

    #[tokio::test]
    async fn rules_match_the_helper() {
        let fake = Arc::new(FakeStorage::new());
        let c = StorageClient::new(fake.clone());
        let base = c.volume_create(&vol("dsk-i-1"), 4096).await.unwrap();
        c.volume_protect(&base.reference()).await.unwrap();
        let snap = c
            .volume_snapshot(&base.reference(), &vol("dsk-s-1"))
            .await
            .unwrap();
        assert!(!snap.read_only);

        let wrong = VolumeRef {
            name: base.name.clone(),
            uuid: "other".into(),
        };
        let err = c.volume_remove(&wrong).await.unwrap_err();
        assert!(err.is(ErrorCode::OwnershipMismatch));

        let t = TargetName::parse("dsk-s-1").unwrap();
        let iqn = Iqn::parse("iqn.2026-11.invalid.diskora:client-1").unwrap();
        let chap = ChapCredentials::new("u", "abcdefghijklmn").unwrap();
        c.target_ensure(&t, &snap.reference(), &iqn, &chap, &[])
            .await
            .unwrap();
        assert!(c
            .volume_remove(&snap.reference())
            .await
            .unwrap_err()
            .is(ErrorCode::Busy));

        fake.set_logged_in(&t, true);
        fake.guest_write(&snap.name, 0, b"hello").unwrap();
        assert!(c.target_remove(&t).await.unwrap_err().is(ErrorCode::Busy));
        fake.set_logged_in(&t, false);
        c.target_remove(&t).await.unwrap();
        c.volume_remove(&snap.reference()).await.unwrap();
        assert_eq!(fake.volume_bytes(&base.name).unwrap(), vec![0; 4096]);
    }

    #[tokio::test]
    async fn extra_luns_follow_the_helper_rules() {
        use crate::LunMapping;
        let fake = Arc::new(FakeStorage::new());
        let c = StorageClient::new(fake.clone());
        let sys = c.volume_create(&vol("dsk-c-1"), 4096).await.unwrap();
        let game = c.volume_create(&vol("dsk-g-1"), 4096).await.unwrap();
        let other = c.volume_create(&vol("dsk-g-2"), 4096).await.unwrap();
        let t = TargetName::parse("dsk-c-1").unwrap();
        let iqn = Iqn::parse("iqn.2026-11.invalid.diskora:client-1").unwrap();
        let chap = ChapCredentials::new("u", "abcdefghijklmn").unwrap();
        let at = |lun: u8, v: &VolumeInfo| LunMapping {
            lun,
            volume: v.reference(),
        };
        let info = c
            .target_ensure(&t, &sys.reference(), &iqn, &chap, &[at(1, &game)])
            .await
            .unwrap();
        assert_eq!(info.luns.len(), 1);
        assert!(c
            .volume_remove(&game.reference())
            .await
            .unwrap_err()
            .is(ErrorCode::Busy));

        // Remapping LUN 1 while logged in is refused and changes nothing.
        fake.set_logged_in(&t, true);
        fake.guest_write(&game.name, 0, b"game").unwrap();
        let err = c
            .target_ensure(&t, &sys.reference(), &iqn, &chap, &[at(1, &other)])
            .await
            .unwrap_err();
        assert!(err.is(ErrorCode::Busy));
        assert_eq!(fake.luns_of(&t).get(&1), Some(&game.name));
        // Adding a LUN is fine.
        c.target_ensure(
            &t,
            &sys.reference(),
            &iqn,
            &chap,
            &[at(1, &game), at(2, &other)],
        )
        .await
        .unwrap();
        fake.set_logged_in(&t, false);
        c.target_ensure(&t, &sys.reference(), &iqn, &chap, &[])
            .await
            .unwrap();
        assert!(fake.luns_of(&t).is_empty());
        c.volume_remove(&game.reference()).await.unwrap();
    }
}
