//! Running the storage tools. Arguments are always passed as separate argv
//! entries, never through a shell.

use std::ffi::OsStr;
use std::io::Write;
use std::process::{Command, Stdio};
use std::time::Duration;

use crate::error::{HelperError, HelperResult, Progress};

fn describe(program: &str, args: &[&OsStr]) -> String {
    let mut s = program.to_owned();
    for a in args {
        s.push(' ');
        s.push_str(&a.to_string_lossy());
    }
    s
}

fn tail(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(bytes);
    let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    lines[lines.len().saturating_sub(6)..].join(" | ")
}

fn command(program: &str, args: &[&OsStr]) -> Command {
    let mut cmd = Command::new(program);
    cmd.args(args)
        .env("LC_ALL", "C")
        .env("LVM_SUPPRESS_FD_WARNINGS", "1")
        .stdin(Stdio::null());
    cmd
}

/// Runs to completion; returns stdout. A nonzero exit is a backend error
/// carrying the command and the tail of stderr.
pub fn run(program: &str, args: &[&OsStr]) -> HelperResult<String> {
    run_input(program, args, None)
}

pub fn run_input(program: &str, args: &[&OsStr], input: Option<&str>) -> HelperResult<String> {
    let mut cmd = command(program, args);
    if input.is_some() {
        cmd.stdin(Stdio::piped());
    }
    let mut child = cmd
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| HelperError::backend(format!("cannot run {program}: {e}")))?;
    if let Some(text) = input {
        let mut stdin = child.stdin.take().expect("piped");
        stdin
            .write_all(text.as_bytes())
            .map_err(|e| HelperError::io(program, &e))?;
    }
    let out = child
        .wait_with_output()
        .map_err(|e| HelperError::io(program, &e))?;
    if !out.status.success() {
        return Err(HelperError::backend(format!(
            "`{}` failed ({}): {}",
            describe(program, args),
            out.status,
            tail(&out.stderr)
        )));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Runs a long command, calling `progress(0, total)` about once a second so
/// the client knows the helper is alive. Kills the command if the client goes
/// away.
pub fn run_long(
    program: &str,
    args: &[&OsStr],
    total: u64,
    progress: Progress<'_>,
) -> HelperResult<()> {
    let log = tempfile_path(program);
    let stderr = std::fs::File::create(&log).map_err(|e| HelperError::io(log.display(), &e))?;
    let mut child = command(program, args)
        .stdout(Stdio::null())
        .stderr(stderr)
        .spawn()
        .map_err(|e| HelperError::backend(format!("cannot run {program}: {e}")))?;
    let status = loop {
        if let Some(status) = child.try_wait().map_err(|e| HelperError::io(program, &e))? {
            break status;
        }
        if !progress(0, total) {
            let _ = child.kill();
            let _ = child.wait();
            let _ = std::fs::remove_file(&log);
            return Err(HelperError::cancelled());
        }
        std::thread::sleep(Duration::from_secs(1));
    };
    let err = std::fs::read(&log).unwrap_or_default();
    let _ = std::fs::remove_file(&log);
    if !status.success() {
        return Err(HelperError::backend(format!(
            "`{}` failed ({status}): {}",
            describe(program, args),
            tail(&err)
        )));
    }
    Ok(())
}

fn tempfile_path(program: &str) -> std::path::PathBuf {
    let mut bytes = [0u8; 8];
    let _ = getrandom::getrandom(&mut bytes);
    let suffix: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    std::env::temp_dir().join(format!("diskora-helper-{program}-{suffix}.log"))
}

/// `&OsStr` views of mixed string and path arguments.
#[macro_export]
macro_rules! args {
    ($($a:expr),* $(,)?) => {
        &[$(::std::ffi::OsStr::new(&$a)),*]
    };
}
