//! Import and export paths, confined to the configured directories.

use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};

use crate::error::{HelperError, HelperResult};
use diskora_storage::ErrorCode;

fn not_allowed(message: impl Into<String>) -> HelperError {
    HelperError::new(ErrorCode::PathNotAllowed, message)
}

fn canonical_dirs(dirs: &[PathBuf]) -> Vec<PathBuf> {
    dirs.iter().filter_map(|d| d.canonicalize().ok()).collect()
}

/// Resolves `path` to a regular file inside one of `dirs` (nested is fine)
/// and opens it. The opened file's real path is checked again, so a path
/// swapped for a symlink between the checks is still refused.
pub fn open_import(path: &Path, dirs: &[PathBuf]) -> HelperResult<(PathBuf, File)> {
    let roots = canonical_dirs(dirs);
    if roots.is_empty() {
        return Err(not_allowed("no import directory is configured"));
    }
    let real = path
        .canonicalize()
        .map_err(|e| HelperError::not_found(format!("{}: {e}", path.display())))?;
    if !roots.iter().any(|r| real.starts_with(r) && real != *r) {
        return Err(not_allowed(format!(
            "{} is outside the import directories",
            path.display()
        )));
    }
    if !real.is_file() {
        return Err(HelperError::invalid(format!(
            "{} is not a regular file",
            real.display()
        )));
    }
    let file = File::open(&real).map_err(|e| HelperError::io(real.display(), &e))?;
    let meta = file
        .metadata()
        .map_err(|e| HelperError::io(real.display(), &e))?;
    if !meta.is_file() {
        return Err(HelperError::invalid(format!(
            "{} is not a regular file",
            real.display()
        )));
    }
    recheck(&file, &real, &roots)?;
    Ok((real, file))
}

/// Creates a new file directly inside one of `dirs`. Never overwrites and
/// never follows a symlink in the final component.
pub fn create_export(path: &Path, dirs: &[PathBuf]) -> HelperResult<(PathBuf, File)> {
    let roots = canonical_dirs(dirs);
    if roots.is_empty() {
        return Err(not_allowed("no export directory is configured"));
    }
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|n| !n.starts_with('.') && !n.is_empty())
        .ok_or_else(|| not_allowed(format!("{} has no usable file name", path.display())))?;
    let parent = path
        .parent()
        .ok_or_else(|| not_allowed("export path needs a directory"))?
        .canonicalize()
        .map_err(|e| HelperError::not_found(format!("{}: {e}", path.display())))?;
    if !roots.contains(&parent) {
        return Err(not_allowed(format!(
            "{} is not directly inside an export directory",
            path.display()
        )));
    }
    let real = parent.join(name);
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o640).custom_flags(libc::O_NOFOLLOW);
    }
    let file = options.open(&real).map_err(|e| match e.kind() {
        std::io::ErrorKind::AlreadyExists => HelperError::new(
            ErrorCode::Exists,
            format!("{} already exists", real.display()),
        ),
        _ => HelperError::io(real.display(), &e),
    })?;
    recheck(&file, &real, &roots)?;
    Ok((real, file))
}

#[cfg(target_os = "linux")]
fn recheck(file: &File, expected: &Path, roots: &[PathBuf]) -> HelperResult<()> {
    use std::os::fd::AsRawFd;
    let actual = std::fs::read_link(format!("/proc/self/fd/{}", file.as_raw_fd()))
        .map_err(|e| HelperError::io("/proc/self/fd", &e))?;
    if actual != expected || !roots.iter().any(|r| actual.starts_with(r)) {
        return Err(not_allowed(format!(
            "{} resolved to {} while opening",
            expected.display(),
            actual.display()
        )));
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn recheck(_file: &File, _expected: &Path, _roots: &[PathBuf]) -> HelperResult<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn imports_stay_inside() {
        let root = tempfile::tempdir().unwrap();
        let import = root.path().join("import");
        let outside = root.path().join("outside");
        std::fs::create_dir_all(import.join("nested")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(import.join("nested/a.img"), b"x").unwrap();
        std::fs::write(outside.join("secret"), b"s").unwrap();
        let dirs = vec![import.clone()];

        assert!(open_import(&import.join("nested/a.img"), &dirs).is_ok());
        let escape = import.join("..").join("outside").join("secret");
        assert_eq!(
            open_import(&escape, &dirs).unwrap_err().code,
            ErrorCode::PathNotAllowed
        );
        assert_eq!(
            open_import(&import.join("nested"), &dirs).unwrap_err().code,
            ErrorCode::InvalidRequest
        );
        assert_eq!(
            open_import(&import, &dirs).unwrap_err().code,
            ErrorCode::PathNotAllowed
        );
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(outside.join("secret"), import.join("link")).unwrap();
            assert_eq!(
                open_import(&import.join("link"), &dirs).unwrap_err().code,
                ErrorCode::PathNotAllowed
            );
        }
    }

    #[test]
    fn exports_are_new_direct_children() {
        let root = tempfile::tempdir().unwrap();
        let export = root.path().join("export");
        std::fs::create_dir_all(export.join("sub")).unwrap();
        let dirs = vec![export.clone()];
        assert!(create_export(&export.join("a.raw"), &dirs).is_ok());
        assert_eq!(
            create_export(&export.join("a.raw"), &dirs)
                .unwrap_err()
                .code,
            ErrorCode::Exists
        );
        assert_eq!(
            create_export(&export.join("sub/b.raw"), &dirs)
                .unwrap_err()
                .code,
            ErrorCode::PathNotAllowed
        );
        assert_eq!(
            create_export(&export.join(".hidden"), &dirs)
                .unwrap_err()
                .code,
            ErrorCode::PathNotAllowed
        );
        assert_eq!(
            create_export(&root.path().join("c.raw"), &dirs)
                .unwrap_err()
                .code,
            ErrorCode::PathNotAllowed
        );
    }
}
