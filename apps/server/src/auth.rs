//! Bootstrap admin token, read from a file only its owner can access.

use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime};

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

/// How often a request may trigger a look at the token file.
const RELOAD_CHECK: Duration = Duration::from_secs(5);

/// The bootstrap token, re-read when its file changes, so it can be rotated
/// without a restart (`diskora token rotate-bootstrap`). A replacement that
/// fails the permission or strength checks is refused and logged, and the
/// previous token stays valid.
pub struct BootstrapToken {
    path: Option<PathBuf>,
    current: RwLock<AdminToken>,
    stamp: Mutex<(Instant, Option<SystemTime>)>,
}

impl fmt::Debug for BootstrapToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("BootstrapToken(<redacted>)")
    }
}

fn modified(path: &Path) -> Option<SystemTime> {
    std::fs::metadata(path).and_then(|m| m.modified()).ok()
}

impl BootstrapToken {
    pub fn load(path: &Path) -> Result<Self, TokenError> {
        let token = AdminToken::load(path)?;
        Ok(Self {
            path: Some(path.to_path_buf()),
            current: RwLock::new(token),
            stamp: Mutex::new((Instant::now(), modified(path))),
        })
    }

    /// A token that never reloads (tests, embedded use).
    pub fn fixed(token: AdminToken) -> Self {
        Self {
            path: None,
            current: RwLock::new(token),
            stamp: Mutex::new((Instant::now(), None)),
        }
    }

    /// Re-reads the file if it changed. Returns whether the token changed.
    pub fn refresh(&self) -> bool {
        let Some(path) = &self.path else { return false };
        let now_m = modified(path);
        {
            let mut stamp = self.stamp.lock().unwrap_or_else(|e| e.into_inner());
            stamp.0 = Instant::now();
            if stamp.1 == now_m {
                return false;
            }
            stamp.1 = now_m;
        }
        match AdminToken::load(path) {
            Ok(token) => {
                *self.current.write().unwrap_or_else(|e| e.into_inner()) = token;
                tracing::info!(path = %path.display(), "bootstrap token reloaded");
                true
            }
            Err(err) => {
                tracing::error!(error = %err, "bootstrap token file changed but was refused; keeping the previous token");
                false
            }
        }
    }

    pub fn matches_header(&self, header: &str) -> bool {
        let due = self
            .stamp
            .lock()
            .map(|s| s.0.elapsed() >= RELOAD_CHECK)
            .unwrap_or(true);
        if due {
            self.refresh();
        }
        self.current
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .matches_header(header)
    }
}

/// A new random bootstrap token: 48 characters from a URL-safe alphabet.
pub fn generate_token() -> String {
    const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut bytes = [0u8; 48];
    getrandom::getrandom(&mut bytes).expect("system random source");
    bytes
        .iter()
        .map(|b| char::from(ALPHABET[usize::from(*b) % ALPHABET.len()]))
        .collect()
}

/// Writes `token` to `path` atomically, readable by its owner only: a
/// temporary file in the same directory, flushed, then renamed over.
pub fn write_token_file(path: &Path, token: &str) -> std::io::Result<()> {
    use std::io::Write;
    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let tmp = dir.join(format!(
        ".{}.tmp-{}",
        path.file_name().and_then(|n| n.to_str()).unwrap_or("token"),
        std::process::id()
    ));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&tmp)?;
    let result = file
        .write_all(
            format!(
                "{token}
"
            )
            .as_bytes(),
        )
        .and_then(|()| file.sync_all())
        .and_then(|()| std::fs::rename(&tmp, path));
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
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
    fn bootstrap_token_reloads_and_refuses_weak_replacements() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("admin.token");
        let first = generate_token();
        write_token_file(&path, &first).unwrap();
        let token = BootstrapToken::load(&path).unwrap();
        assert!(token.matches_header(&format!("Bearer {first}")));

        let second = generate_token();
        std::thread::sleep(std::time::Duration::from_millis(20));
        write_token_file(&path, &second).unwrap();
        assert!(token.refresh());
        assert!(!token.matches_header(&format!("Bearer {first}")));
        assert!(token.matches_header(&format!("Bearer {second}")));

        std::thread::sleep(std::time::Duration::from_millis(20));
        write_token_file(&path, "short").unwrap();
        assert!(!token.refresh());
        assert!(token.matches_header(&format!("Bearer {second}")));
    }

    #[test]
    fn debug_is_redacted() {
        let token = AdminToken::new(&"s".repeat(40)).unwrap();
        assert!(!format!("{token:?}").contains("sss"));
    }
}
