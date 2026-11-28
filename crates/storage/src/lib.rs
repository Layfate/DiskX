//! Diskora storage: the typed protocol between the unprivileged control plane
//! and the restricted storage helper, a socket client for it, and an
//! in-memory backend with the same rules for tests.

pub mod fake;
pub mod names;
pub mod protocol;

#[cfg(unix)]
mod client;

use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

#[cfg(unix)]
pub use client::HelperClient;
pub use names::{ChapCredentials, Iqn, IqnPrefix, NameError, TargetName, VolumeName};
pub use protocol::{
    check_luns, CacheStatus, ErrorCode, ImportResult, LunInfo, LunMapping, PartitionLayout,
    PoolStatus, Reply, Request, SourceFormat, SyncResult, TargetInfo, VolumeInfo, VolumeRef,
    MAX_LUN,
};

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;
pub type ProgressFn = Arc<dyn Fn(u64, u64) + Send + Sync>;

/// Progress reporting and cancellation for one call.
#[derive(Clone, Default)]
pub struct CallOptions {
    pub progress: Option<ProgressFn>,
    pub cancel: Option<Arc<AtomicBool>>,
}

impl CallOptions {
    pub fn cancelled(&self) -> bool {
        self.cancel
            .as_ref()
            .is_some_and(|c| c.load(Ordering::SeqCst))
    }

    pub fn report(&self, done: u64, total: u64) {
        if let Some(progress) = &self.progress {
            progress(done, total);
        }
    }
}

#[derive(Debug, Clone, thiserror::Error)]
pub enum StorageError {
    #[error("storage helper unavailable: {0}")]
    Unavailable(String),
    #[error("storage helper protocol error: {0}")]
    Protocol(String),
    #[error("storage helper refused {op}: {code}: {message}", code = .code.as_str())]
    Remote {
        op: &'static str,
        code: ErrorCode,
        message: String,
    },
    #[error("storage operation cancelled")]
    Cancelled,
}

impl StorageError {
    pub fn code(&self) -> Option<ErrorCode> {
        match self {
            Self::Remote { code, .. } => Some(*code),
            Self::Cancelled => Some(ErrorCode::Cancelled),
            _ => None,
        }
    }

    pub fn is(&self, code: ErrorCode) -> bool {
        self.code() == Some(code)
    }
}

/// Something that executes helper requests: the real socket client or the
/// in-memory fake.
pub trait Storage: Send + Sync {
    fn call(
        &self,
        request: Request,
        options: CallOptions,
    ) -> BoxFuture<'_, Result<Reply, StorageError>>;
}

/// Typed wrappers over [`Storage::call`].
#[derive(Clone)]
pub struct StorageClient {
    inner: Arc<dyn Storage>,
}

fn unexpected(op: &'static str, reply: &Reply) -> StorageError {
    StorageError::Protocol(format!("unexpected reply to {op}: {reply:?}"))
}

macro_rules! expect {
    ($self:ident, $req:expr, $opts:expr, $pat:pat => $out:expr) => {{
        let request = $req;
        let op = request.op();
        match $self.inner.call(request, $opts).await? {
            $pat => Ok($out),
            other => Err(unexpected(op, &other)),
        }
    }};
}

impl StorageClient {
    pub fn new(inner: Arc<dyn Storage>) -> Self {
        Self { inner }
    }

    pub async fn pool_status(&self) -> Result<PoolStatus, StorageError> {
        expect!(self, Request::PoolStatus {}, CallOptions::default(), Reply::Pool(p) => p)
    }

    pub async fn volume_list(&self) -> Result<Vec<VolumeInfo>, StorageError> {
        expect!(self, Request::VolumeList {}, CallOptions::default(), Reply::Volumes(v) => v)
    }

    pub async fn volume_create(
        &self,
        name: &VolumeName,
        size_bytes: u64,
    ) -> Result<VolumeInfo, StorageError> {
        expect!(self, Request::VolumeCreate { name: name.clone(), size_bytes },
            CallOptions::default(), Reply::Volume(v) => v)
    }

    pub async fn volume_snapshot(
        &self,
        source: &VolumeRef,
        name: &VolumeName,
    ) -> Result<VolumeInfo, StorageError> {
        expect!(self, Request::VolumeSnapshot { source: source.clone(), name: name.clone() },
            CallOptions::default(), Reply::Volume(v) => v)
    }

    pub async fn volume_protect(&self, volume: &VolumeRef) -> Result<(), StorageError> {
        expect!(self, Request::VolumeProtect { volume: volume.clone() },
            CallOptions::default(), Reply::Done => ())
    }

    pub async fn volume_remove(&self, volume: &VolumeRef) -> Result<(), StorageError> {
        expect!(self, Request::VolumeRemove { volume: volume.clone() },
            CallOptions::default(), Reply::Done => ())
    }

    pub async fn source_inspect(
        &self,
        path: PathBuf,
        format: SourceFormat,
    ) -> Result<u64, StorageError> {
        expect!(self, Request::SourceInspect { path, format },
            CallOptions::default(), Reply::Source { virtual_size } => virtual_size)
    }

    pub async fn volume_import(
        &self,
        volume: &VolumeRef,
        path: PathBuf,
        format: SourceFormat,
        options: CallOptions,
    ) -> Result<ImportResult, StorageError> {
        expect!(self, Request::VolumeImport { volume: volume.clone(), path, format },
            options, Reply::Imported(r) => r)
    }

    pub async fn volume_sync(
        &self,
        volume: &VolumeRef,
        path: PathBuf,
        options: CallOptions,
    ) -> Result<SyncResult, StorageError> {
        expect!(self, Request::VolumeSync { volume: volume.clone(), path },
            options, Reply::Synced(r) => r)
    }

    pub async fn wim_deploy(
        &self,
        volume: &VolumeRef,
        path: PathBuf,
        index: u32,
        options: CallOptions,
    ) -> Result<ImportResult, StorageError> {
        expect!(self, Request::WimDeploy { volume: volume.clone(), path, index },
            options, Reply::Imported(r) => r)
    }

    pub async fn volume_digest(
        &self,
        volume: &VolumeRef,
        length: u64,
        options: CallOptions,
    ) -> Result<String, StorageError> {
        expect!(self, Request::VolumeDigest { volume: volume.clone(), length },
            options, Reply::Digest { blake3 } => blake3)
    }

    pub async fn volume_export(
        &self,
        volume: &VolumeRef,
        length: u64,
        path: PathBuf,
        options: CallOptions,
    ) -> Result<String, StorageError> {
        expect!(self, Request::VolumeExport { volume: volume.clone(), length, path },
            options, Reply::Digest { blake3 } => blake3)
    }

    pub async fn target_ensure(
        &self,
        name: &TargetName,
        volume: &VolumeRef,
        initiator: &Iqn,
        chap: &ChapCredentials,
        luns: &[LunMapping],
    ) -> Result<TargetInfo, StorageError> {
        expect!(self, Request::TargetEnsure {
                name: name.clone(),
                volume: volume.clone(),
                initiator: initiator.clone(),
                chap: chap.clone(),
                luns: luns.to_vec(),
            },
            CallOptions::default(), Reply::Target(t) => t)
    }

    pub async fn target_remove(&self, name: &TargetName) -> Result<(), StorageError> {
        expect!(self, Request::TargetRemove { name: name.clone() },
            CallOptions::default(), Reply::Done => ())
    }

    pub async fn target_sessions(&self, name: &TargetName) -> Result<Vec<Iqn>, StorageError> {
        expect!(self, Request::TargetSessions { name: name.clone() },
            CallOptions::default(), Reply::Sessions(s) => s)
    }

    pub async fn cache_status(&self) -> Result<CacheStatus, StorageError> {
        expect!(self, Request::CacheStatus {}, CallOptions::default(), Reply::Cache(c) => c)
    }

    pub async fn cache_attach(&self) -> Result<CacheStatus, StorageError> {
        expect!(self, Request::CacheAttach {}, CallOptions::default(), Reply::Cache(c) => c)
    }

    pub async fn cache_detach(&self) -> Result<CacheStatus, StorageError> {
        expect!(self, Request::CacheDetach {}, CallOptions::default(), Reply::Cache(c) => c)
    }

    pub async fn target_list(&self) -> Result<Vec<TargetInfo>, StorageError> {
        expect!(self, Request::TargetList {}, CallOptions::default(), Reply::Targets(t) => t)
    }
}

/// Lowercase hex BLAKE3 of `bytes`.
pub fn blake3_hex(bytes: &[u8]) -> String {
    blake3::hash(bytes).to_hex().to_string()
}
