//! Bootstrap admin token, read from a file only its owner can access.

use std::fmt;
use std::path::{Path, PathBuf};

use subtle::ConstantTimeEq;

const MIN_TOKEN_LEN: usize = 32;

#[derive(Clone)]
pub struct AdminToken(String);

#[derive(Debug, thiserror::Error)]
pub enum TokenError {
    #[error("cannot read token file {path}: {source}")]
    Read {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error(
        "token file {path} is accessible by group or others (mode {mode:o}); run `chmod 600` on it"
    )]
    Permissions { path: PathBuf, mode: u32 },
    #[error("token in {0} must be at least {MIN_TOKEN_LEN} characters with no whitespace")]
    Weak(PathBuf),
}

impl AdminToken {
    pub fn load(path: &Path) -> Result<Self, TokenError> {
        check_permissions(path)?;
        let raw = std::fs::read_to_string(path).map_err(|source| TokenError::Read {
            path: path.to_path_buf(),
            source,
        })?;
        Self::new(raw.trim()).ok_or_else(|| TokenError::Weak(path.to_path_buf()))
    }

    pub fn new(value: &str) -> Option<Self> {
        let ok = value.len() >= MIN_TOKEN_LEN && value.bytes().all(|b| b.is_ascii_graphic());
        ok.then(|| Self(value.to_owned()))
    }

    pub fn expose(&self) -> &str {
        &self.0
    }

    /// Checks an `Authorization` header value of the form `Bearer <token>`.
    pub fn matches_header(&self, header: &str) -> bool {
        let Some(presented) = header.strip_prefix("Bearer ") else {
            return false;
        };
        presented.as_bytes().ct_eq(self.0.as_bytes()).into()
    }
}

impl fmt::Debug for AdminToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("AdminToken(<redacted>)")
    }
}

#[cfg(unix)]
fn check_permissions(path: &Path) -> Result<(), TokenError> {
    use std::os::unix::fs::PermissionsExt;
    let meta = std::fs::metadata(path).map_err(|source| TokenError::Read {
        path: path.to_path_buf(),
        source,
    })?;
    let mode = meta.permissions().mode() & 0o777;
    if mode & 0o077 != 0 {
        return Err(TokenError::Permissions {
            path: path.to_path_buf(),
            mode,
        });
    }
    Ok(())
}

/// Windows is a development platform only; ACLs are not inspected.
#[cfg(not(unix))]
fn check_permissions(_path: &Path) -> Result<(), TokenError> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_matching() {
        let token = AdminToken::new(&"a".repeat(40)).unwrap();
        assert!(token.matches_header(&format!("Bearer {}", "a".repeat(40))));
        assert!(!token.matches_header(&format!("Bearer {}", "a".repeat(39))));
        assert!(!token.matches_header(&format!("bearer {}", "a".repeat(40))));
        assert!(!token.matches_header(&"a".repeat(40)));
    }

    #[test]
    fn rejects_weak_tokens() {
        assert!(AdminToken::new("short").is_none());
        assert!(AdminToken::new(&format!("{} x", "a".repeat(40))).is_none());
    }

    #[test]
    fn debug_is_redacted() {
        let token = AdminToken::new(&"s".repeat(40)).unwrap();
        assert!(!format!("{token:?}").contains("sss"));
    }
}
