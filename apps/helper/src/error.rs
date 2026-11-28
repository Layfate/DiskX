use diskora_storage::ErrorCode;

/// An operation failure with a stable protocol code.
#[derive(Debug, Clone)]
pub struct HelperError {
    pub code: ErrorCode,
    pub message: String,
}

impl HelperError {
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    pub fn invalid(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::InvalidRequest, message)
    }

    pub fn backend(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::Backend, message)
    }

    pub fn busy(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::Busy, message)
    }

    pub fn not_found(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::NotFound, message)
    }

    pub fn cancelled() -> Self {
        Self::new(ErrorCode::Cancelled, "the client went away")
    }

    /// Wraps an I/O error from `what` (a path or step) as a backend failure.
    pub fn io(what: impl std::fmt::Display, err: &std::io::Error) -> Self {
        Self::backend(format!("{what}: {err}"))
    }
}

impl std::fmt::Display for HelperError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code.as_str(), self.message)
    }
}

pub type HelperResult<T> = Result<T, HelperError>;

/// Progress callback: `(done, total)`. Returns false when the caller has gone
/// away and the operation should stop.
pub type Progress<'a> = &'a (dyn Fn(u64, u64) -> bool + Sync);
