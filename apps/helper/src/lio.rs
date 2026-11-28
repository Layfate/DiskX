//! LIO iSCSI exports through the kernel's configfs interface.
//!
//! Every Diskora export is one iblock backstore and one target with a single
//! TPG, LUN 0, one explicit ACL with one-way CHAP, and one portal. Names:
//!
//!   backstore  <configfs>/core/iblock_7480/<target name>
//!   target     <configfs>/iscsi/<iqn prefix>:<target name>
//!
//! Nothing is written to the saved targetcli configuration; Diskora's catalog
//! is the record, and exports are recreated from it.

use std::fs;
use std::net::SocketAddrV4;
use std::path::{Path, PathBuf};

use diskora_storage::{ChapCredentials, Iqn, IqnPrefix, TargetInfo, TargetName, VolumeName};

use crate::error::{HelperError, HelperResult};

/// HBA directory holding Diskora backstores.
pub const HBA: &str = "iblock_7480";
const TPG: &str = "tpgt_1";
const LUN: &str = "lun_0";

pub struct Lio {
    pub root: PathBuf,
    pub prefix: IqnPrefix,
    pub portal: SocketAddrV4,
}

fn io(path: &Path, err: &std::io::Error) -> HelperError {
    HelperError::io(path.display(), err)
}

fn write_attr(path: &Path, value: &str) -> HelperResult<()> {
    fs::write(path, value).map_err(|e| io(path, &e))
}

fn read_attr(path: &Path) -> HelperResult<String> {
    fs::read_to_string(path)
        .map(|s| s.trim_end_matches(['\n', '\0']).to_owned())
        .map_err(|e| io(path, &e))
}

fn mkdir(path: &Path) -> HelperResult<()> {
    match fs::create_dir(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        Err(e) => Err(io(path, &e)),
    }
}

fn rmdir_if_present(path: &Path) -> HelperResult<()> {
    match fs::remove_dir(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(io(path, &e)),
    }
}

fn unlink_all_links(dir: &Path) -> HelperResult<()> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Ok(());
    };
    for entry in entries.flatten() {
        let p = entry.path();
        if fs::symlink_metadata(&p).is_ok_and(|m| m.file_type().is_symlink()) {
            fs::remove_file(&p).map_err(|e| io(&p, &e))?;
        }
    }
    Ok(())
}

fn subdirs(dir: &Path) -> Vec<String> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .filter_map(|e| e.file_name().into_string().ok())
        .collect();
    names.sort();
    names
}

#[cfg(unix)]
fn symlink(original: &Path, link: &Path) -> HelperResult<()> {
    match std::os::unix::fs::symlink(original, link) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        Err(e) => Err(io(link, &e)),
    }
}

#[cfg(not(unix))]
fn symlink(_original: &Path, link: &Path) -> HelperResult<()> {
    Err(HelperError::backend(format!(
        "{}: configfs needs Linux",
        link.display()
    )))
}

/// Whether an ACL `info` attribute describes a session. Anything but the
/// kernel's explicit "no session" text counts as attached, so an unexpected
/// format errs on the side of keeping the export.
pub fn info_has_session(info: &str) -> bool {
    !info.contains("No active iSCSI Session")
}

fn random_secret() -> String {
    const ALPHABET: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz23456789";
    let mut out = String::with_capacity(16);
    while out.len() < 16 {
        let mut bytes = [0u8; 32];
        let _ = getrandom::getrandom(&mut bytes);
        for b in bytes {
            // Rejection sampling keeps the distribution uniform.
            if usize::from(b) < 256 - 256 % ALPHABET.len() && out.len() < 16 {
                out.push(char::from(ALPHABET[usize::from(b) % ALPHABET.len()]));
            }
        }
    }
    out
}

impl Lio {
    fn iqn(&self, name: &TargetName) -> HelperResult<Iqn> {
        Iqn::with_suffix(&self.prefix, name.as_str())
            .map_err(|e| HelperError::invalid(e.to_string()))
    }

    fn backstore_dir(&self, name: &TargetName) -> PathBuf {
        self.root.join("core").join(HBA).join(name.as_str())
    }

    fn tpg_dir(&self, iqn: &Iqn) -> PathBuf {
        self.root.join("iscsi").join(iqn.as_str()).join(TPG)
    }

    fn portal_name(&self) -> String {
        format!("{}:{}", self.portal.ip(), self.portal.port())
    }

    /// Loads the iSCSI fabric if needed. Requires the target modules.
    pub fn ensure_fabric(&self) -> HelperResult<()> {
        if !self.root.is_dir() {
            return Err(HelperError::backend(format!(
                "{} is missing: load target_core_mod and mount configfs",
                self.root.display()
            )));
        }
        mkdir(&self.root.join("iscsi"))?;
        mkdir(&self.root.join("core").join(HBA))
    }

    /// Volume names of every Diskora backstore, for "is it exported" checks.
    pub fn exported_devices(&self) -> Vec<String> {
        let hba = self.root.join("core").join(HBA);
        subdirs(&hba)
            .into_iter()
            .filter(|n| TargetName::parse(n).is_ok())
            .filter_map(|n| read_attr(&hba.join(n).join("udev_path")).ok())
            .collect()
    }

    fn ensure_backstore(
        &self,
        name: &TargetName,
        device: &Path,
        serial: &str,
    ) -> HelperResult<bool> {
        let dir = self.backstore_dir(name);
        let dev = device.to_string_lossy().into_owned();
        if dir.is_dir() {
            let current = read_attr(&dir.join("udev_path"))?;
            if current != dev {
                return Err(HelperError::new(
                    diskora_storage::ErrorCode::Exists,
                    format!("backstore {name} already exports {current}"),
                ));
            }
            return Ok(false);
        }
        mkdir(&dir)?;
        let built = (|| {
            write_attr(&dir.join("control"), &format!("udev_path={dev}"))?;
            write_attr(&dir.join("udev_path"), &dev)?;
            write_attr(&dir.join("enable"), "1")
        })();
        if let Err(err) = built {
            let _ = rmdir_if_present(&dir);
            return Err(err);
        }
        // A stable unit serial per volume; best effort, as it is cosmetic for
        // Linux initiators and only affects disk identity on Windows.
        if let Err(err) = write_attr(&dir.join("wwn").join("vpd_unit_serial"), serial) {
            tracing::warn!(backstore = %name, error = %err, "cannot set unit serial");
        }
        Ok(true)
    }

    /// Creates or updates the export of `device` as target `name`.
    pub fn ensure(
        &self,
        name: &TargetName,
        device: &Path,
        serial: &str,
        initiator: &Iqn,
        chap: &ChapCredentials,
    ) -> HelperResult<TargetInfo> {
        self.ensure_fabric()?;
        let iqn = self.iqn(name)?;
        let target_dir = self.root.join("iscsi").join(iqn.as_str());
        let fresh_target = !target_dir.is_dir();
        let fresh_backstore = self.ensure_backstore(name, device, serial)?;
        let result = self.build_target(name, &iqn, initiator, chap);
        if let Err(err) = result {
            if fresh_target {
                let _ = self.teardown(&iqn);
            }
            if fresh_backstore {
                let _ = rmdir_if_present(&self.backstore_dir(name));
            }
            return Err(err);
        }
        self.info(name)?
            .ok_or_else(|| HelperError::backend(format!("{name} missing after creation")))
    }

    fn build_target(
        &self,
        name: &TargetName,
        iqn: &Iqn,
        initiator: &Iqn,
        chap: &ChapCredentials,
    ) -> HelperResult<()> {
        let tpg = self.tpg_dir(iqn);
        mkdir(tpg.parent().expect("has parent"))?;
        mkdir(&tpg)?;
        for (attr, value) in [
            ("generate_node_acls", "0"),
            ("demo_mode_write_protect", "1"),
            ("cache_dynamic_acls", "0"),
            ("authentication", "1"),
        ] {
            write_attr(&tpg.join("attrib").join(attr), value)?;
        }
        mkdir(&tpg.join("np").join(self.portal_name()))?;
        let lun = tpg.join("lun").join(LUN);
        mkdir(&lun)?;
        symlink(&self.backstore_dir(name), &lun.join(name.as_str()))?;

        // Exactly one ACL: drop any other initiator's (none can be logged in
        // to a target only this ACL could open, but check anyway).
        let acls = tpg.join("acls");
        for other in subdirs(&acls) {
            if other != initiator.as_str() {
                let dir = acls.join(&other);
                if info_has_session(&read_attr(&dir.join("info")).unwrap_or_default()) {
                    return Err(HelperError::busy(format!("{other} is logged in to {name}")));
                }
                remove_acl(&dir)?;
            }
        }
        let acl = acls.join(initiator.as_str());
        mkdir(&acl)?;
        write_attr(&acl.join("auth").join("userid"), chap.user())?;
        write_attr(&acl.join("auth").join("password"), chap.secret())?;
        let mapped = acl.join(LUN);
        mkdir(&mapped)?;
        symlink(&lun, &mapped.join(name.as_str()))?;
        write_attr(&tpg.join("enable"), "1")
    }

    /// Logged-in initiators of `name`.
    pub fn sessions(&self, name: &TargetName) -> HelperResult<Vec<Iqn>> {
        let iqn = self.iqn(name)?;
        let acls = self.tpg_dir(&iqn).join("acls");
        if !acls.parent().is_some_and(Path::is_dir) {
            return Err(HelperError::not_found(format!("target {name} not found")));
        }
        Ok(subdirs(&acls)
            .into_iter()
            .filter(|i| {
                info_has_session(&read_attr(&acls.join(i).join("info")).unwrap_or_default())
            })
            .filter_map(|i| Iqn::parse(&i).ok())
            .collect())
    }

    /// Verified detach and removal. See [`diskora_storage::Request::TargetRemove`].
    pub fn remove(&self, name: &TargetName) -> HelperResult<()> {
        let iqn = self.iqn(name)?;
        let tpg = self.tpg_dir(&iqn);
        let backstore = self.backstore_dir(name);
        if !tpg.is_dir() {
            if backstore.is_dir() {
                // Left behind by an interrupted ensure; nothing can log in to it.
                rmdir_if_present(&backstore)?;
                return Ok(());
            }
            return Err(HelperError::not_found(format!("target {name} not found")));
        }

        // 1. Block new logins: swap each ACL's CHAP secret for a random one.
        // Existing sessions authenticated at login and are not affected.
        let acls = tpg.join("acls");
        let mut saved = Vec::new();
        for initiator in subdirs(&acls) {
            let path = acls.join(&initiator).join("auth").join("password");
            let original = read_attr(&path)?;
            write_attr(&path, &random_secret())?;
            saved.push((path, original));
        }
        // 2. Verify that no session remains. Disabling the TPG would close
        // live sessions, so a logged-in initiator means "busy", not "force".
        let attached = self.sessions(name)?;
        if !attached.is_empty() {
            for (path, original) in saved {
                let _ = write_attr(&path, &original);
            }
            let list: Vec<&str> = attached.iter().map(Iqn::as_str).collect();
            return Err(HelperError::busy(format!(
                "{} still logged in to {name}",
                list.join(", ")
            )));
        }
        // 3. Disable, then remove the export.
        write_attr(&tpg.join("enable"), "0")?;
        self.teardown(&iqn)?;
        rmdir_if_present(&backstore)
    }

    fn teardown(&self, iqn: &Iqn) -> HelperResult<()> {
        let tpg = self.tpg_dir(iqn);
        if tpg.is_dir() {
            let _ = write_attr(&tpg.join("enable"), "0");
            let acls = tpg.join("acls");
            for initiator in subdirs(&acls) {
                remove_acl(&acls.join(initiator))?;
            }
            let lun = tpg.join("lun").join(LUN);
            unlink_all_links(&lun)?;
            rmdir_if_present(&lun)?;
            for np in subdirs(&tpg.join("np")) {
                rmdir_if_present(&tpg.join("np").join(np))?;
            }
            rmdir_if_present(&tpg)?;
        }
        rmdir_if_present(&self.root.join("iscsi").join(iqn.as_str()))
    }

    pub fn info(&self, name: &TargetName) -> HelperResult<Option<TargetInfo>> {
        let iqn = self.iqn(name)?;
        let tpg = self.tpg_dir(&iqn);
        if !tpg.is_dir() {
            return Ok(None);
        }
        let volume = read_attr(&self.backstore_dir(name).join("udev_path"))
            .ok()
            .and_then(|p| {
                Path::new(&p)
                    .file_name()
                    .and_then(|n| n.to_str())
                    .and_then(|n| VolumeName::parse(n).ok())
            });
        let acls = tpg.join("acls");
        let initiators: Vec<Iqn> = subdirs(&acls)
            .iter()
            .filter_map(|i| Iqn::parse(i).ok())
            .collect();
        Ok(Some(TargetInfo {
            name: name.clone(),
            iqn,
            volume,
            initiators,
            logged_in: self.sessions(name)?,
            enabled: read_attr(&tpg.join("enable")).is_ok_and(|v| v == "1"),
            portal: subdirs(&tpg.join("np"))
                .into_iter()
                .next()
                .unwrap_or_default(),
        }))
    }

    pub fn list(&self) -> HelperResult<Vec<TargetInfo>> {
        let prefix = format!("{}:", self.prefix.as_str());
        let mut out = Vec::new();
        for dir in subdirs(&self.root.join("iscsi")) {
            let Some(suffix) = dir.strip_prefix(&prefix) else {
                continue;
            };
            let Ok(name) = TargetName::parse(suffix) else {
                continue;
            };
            if let Some(info) = self.info(&name)? {
                out.push(info);
            }
        }
        Ok(out)
    }
}

fn remove_acl(dir: &Path) -> HelperResult<()> {
    let mapped = dir.join(LUN);
    unlink_all_links(&mapped)?;
    rmdir_if_present(&mapped)?;
    rmdir_if_present(dir)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_detection_is_conservative() {
        assert!(!info_has_session(
            "No active iSCSI Session for Initiator Endpoint: iqn.2026-11.invalid.diskora:client-1\n"
        ));
        assert!(info_has_session(
            "InitiatorName: iqn.2026-11.invalid.diskora:client-1\nSession State: TARG_SESS_STATE_LOGGED_IN\n"
        ));
        assert!(info_has_session(""));
    }

    #[test]
    fn random_secrets_are_valid_chap() {
        for _ in 0..50 {
            let s = random_secret();
            assert!(ChapCredentials::new("u", s).is_ok());
        }
    }
}
