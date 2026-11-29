//! What the agent can observe about its OS, and how it starts power
//! actions. Everything here shells out to the platform's own tools; nothing
//! needs elevated APIs beyond what the shutdown command itself needs.

use std::process::Command;

#[derive(Debug, Clone)]
pub struct Facts {
    pub hostname: String,
    pub os: String,
    pub os_version: String,
    /// `iscsi` when the OS runs from an iSCSI disk, `local` otherwise, and
    /// `None` when it cannot tell.
    pub system_disk: Option<String>,
}

fn clean(s: &str) -> String {
    s.trim()
        .chars()
        .filter(|c| !c.is_control())
        .take(128)
        .collect()
}

#[cfg_attr(target_os = "linux", allow(dead_code))] // Linux reads /proc and /sys instead.
fn output(program: &str, args: &[&str]) -> Option<String> {
    let out = Command::new(program).args(args).output().ok()?;
    out.status
        .success()
        .then(|| clean(&String::from_utf8_lossy(&out.stdout)))
        .filter(|s| !s.is_empty())
}

impl Facts {
    #[cfg(target_os = "linux")]
    pub fn collect() -> Self {
        let hostname = std::fs::read_to_string("/proc/sys/kernel/hostname")
            .map(|s| clean(&s))
            .unwrap_or_else(|_| "unknown".into());
        let pretty = std::fs::read_to_string("/etc/os-release")
            .ok()
            .and_then(|s| {
                s.lines()
                    .find_map(|l| l.strip_prefix("PRETTY_NAME="))
                    .map(|v| clean(v.trim_matches('"')))
            });
        let kernel = std::fs::read_to_string("/proc/sys/kernel/osrelease")
            .map(|s| clean(&s))
            .unwrap_or_default();
        let os_version = match pretty {
            Some(p) => clean(&format!("{p}; kernel {kernel}")),
            None => kernel,
        };
        // Any iSCSI session means the root is (or may be) on the network;
        // the root device's sysfs path names the session when it is.
        let system_disk = std::fs::read_dir("/sys/class/iscsi_session")
            .ok()
            .map(|mut d| if d.next().is_some() { "iscsi" } else { "local" })
            .or(Some("local"))
            .map(str::to_owned);
        Self {
            hostname,
            os: "linux".into(),
            os_version,
            system_disk,
        }
    }

    #[cfg(windows)]
    pub fn collect() -> Self {
        let hostname = std::env::var("COMPUTERNAME")
            .map(|s| clean(&s))
            .unwrap_or_else(|_| "unknown".into());
        let os_version = output("cmd", &["/C", "ver"]).unwrap_or_default();
        let bus = output(
            "powershell",
            &[
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                "(Get-Disk | Where-Object IsBoot | Select-Object -First 1).BusType",
            ],
        );
        let system_disk = bus.map(|b| {
            if b.eq_ignore_ascii_case("iSCSI") {
                "iscsi".to_owned()
            } else {
                "local".to_owned()
            }
        });
        Self {
            hostname,
            os: "windows".into(),
            os_version,
            system_disk,
        }
    }

    #[cfg(not(any(target_os = "linux", windows)))]
    pub fn collect() -> Self {
        Self {
            hostname: output("hostname", &[]).unwrap_or_else(|| "unknown".into()),
            os: std::env::consts::OS.into(),
            os_version: output("uname", &["-r"]).unwrap_or_default(),
            system_disk: None,
        }
    }
}

/// Seconds since the OS booted, if the agent can tell.
pub fn uptime_seconds() -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        let s = std::fs::read_to_string("/proc/uptime").ok()?;
        return s
            .split_whitespace()
            .next()?
            .parse::<f64>()
            .ok()
            .map(|f| f as u64);
    }
    #[cfg(windows)]
    {
        return output(
            "powershell",
            &[
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                "[int64]((Get-Date) - (Get-CimInstance Win32_OperatingSystem).LastBootUpTime).TotalSeconds",
            ],
        )?
        .parse()
        .ok();
    }
    #[allow(unreachable_code)]
    None
}

/// Schedules a reboot or shutdown a few seconds out, so the agent can still
/// report that it started.
pub fn power(kind: &str) -> Result<String, String> {
    #[cfg(windows)]
    let (program, args): (&str, Vec<&str>) = match kind {
        "reboot" => (
            "shutdown",
            vec!["/r", "/t", "5", "/c", "Diskora: reboot requested"],
        ),
        "shutdown" => (
            "shutdown",
            vec!["/s", "/t", "5", "/c", "Diskora: shutdown requested"],
        ),
        other => return Err(format!("unsupported action {other:?}")),
    };
    #[cfg(not(windows))]
    let (program, args): (&str, Vec<&str>) = match kind {
        "reboot" => (
            "systemd-run",
            vec![
                "--on-active=5s",
                "--timer-property=AccuracySec=100ms",
                "systemctl",
                "reboot",
            ],
        ),
        "shutdown" => (
            "systemd-run",
            vec![
                "--on-active=5s",
                "--timer-property=AccuracySec=100ms",
                "systemctl",
                "poweroff",
            ],
        ),
        other => return Err(format!("unsupported action {other:?}")),
    };
    let status = Command::new(program)
        .args(&args)
        .status()
        .map_err(|e| format!("cannot run {program}: {e}"))?;
    if status.success() {
        Ok(format!("{kind} scheduled in 5 seconds"))
    } else {
        Err(format!("{program} exited with {status}"))
    }
}
