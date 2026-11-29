//! systemd readiness notification (`Type=notify`), without a dependency:
//! one datagram to `$NOTIFY_SOCKET`. Outside systemd it does nothing.

/// Sends `state` (for example `READY=1`) to the service manager, if there
/// is one. Failures are logged and otherwise ignored: a missed notification
/// makes systemd time the start out, which is visible on its own.
pub fn notify(state: &str) {
    #[cfg(target_os = "linux")]
    {
        let Some(socket) = std::env::var_os("NOTIFY_SOCKET") else {
            return;
        };
        if let Err(err) = send(&socket, state) {
            tracing::warn!(error = %err, "cannot notify the service manager");
        }
    }
    #[cfg(not(target_os = "linux"))]
    let _ = state;
}

#[cfg(target_os = "linux")]
fn send(socket: &std::ffi::OsStr, state: &str) -> std::io::Result<()> {
    use std::os::linux::net::SocketAddrExt;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::net::{SocketAddr, UnixDatagram};

    let bytes = socket.as_bytes();
    let addr = match bytes.split_first() {
        // An abstract socket: "@name".
        Some((b'@', name)) => SocketAddr::from_abstract_name(name)?,
        Some((b'/', _)) => SocketAddr::from_pathname(std::path::Path::new(socket))?,
        _ => {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "NOTIFY_SOCKET is neither a path nor an abstract name",
            ))
        }
    };
    let sock = UnixDatagram::unbound()?;
    sock.send_to_addr(state.as_bytes(), &addr)?;
    Ok(())
}
