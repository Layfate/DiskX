//! The helper's Unix socket: peer checks and request framing.

use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use diskora_storage::protocol::{Frame, MAX_REQUEST_BYTES};
use diskora_storage::{ErrorCode, Request};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::mpsc;

use crate::service::Service;

pub async fn serve(
    service: Arc<Service>,
    shutdown: impl std::future::Future<Output = ()>,
) -> std::io::Result<()> {
    let config = service.config();
    let path = config.socket.clone();
    match std::fs::symlink_metadata(&path) {
        Ok(meta) if meta.file_type().is_socket() => std::fs::remove_file(&path)?,
        Ok(_) => {
            return Err(std::io::Error::other(format!(
                "{} exists and is not a socket",
                path.display()
            )))
        }
        Err(_) => {}
    }
    let listener = UnixListener::bind(&path)?;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o660))?;
    if let Some(gid) = config.socket_gid {
        std::os::unix::fs::chown(&path, None, Some(gid))?;
    }
    tracing::info!(socket = %path.display(), allowed_uids = ?config.allowed_uids, "helper listening");

    tokio::pin!(shutdown);
    loop {
        tokio::select! {
            () = &mut shutdown => break,
            accepted = listener.accept() => {
                let (stream, _) = match accepted {
                    Ok(pair) => pair,
                    Err(err) => {
                        tracing::warn!(error = %err, "accept failed");
                        continue;
                    }
                };
                let service = service.clone();
                tokio::spawn(async move {
                    if let Err(err) = connection(service, stream).await {
                        tracing::warn!(error = %err, "connection ended with an error");
                    }
                });
            }
        }
    }
    let _ = std::fs::remove_file(&path);
    Ok(())
}

async fn write_frame(
    stream: &mut (impl AsyncWriteExt + Unpin),
    frame: &Frame,
) -> std::io::Result<()> {
    let mut line = serde_json::to_vec(frame).map_err(std::io::Error::other)?;
    line.push(b'\n');
    stream.write_all(&line).await
}

async fn connection(service: Arc<Service>, stream: UnixStream) -> std::io::Result<()> {
    let cred = stream.peer_cred()?;
    let (read, mut write) = stream.into_split();
    let uid = cred.uid();
    if uid != 0 && !service.config().allowed_uids.contains(&uid) {
        tracing::warn!(uid, pid = ?cred.pid(), "refused request from a peer that is not allowed");
        return write_frame(
            &mut write,
            &Frame::Error {
                code: ErrorCode::Forbidden,
                message: format!("uid {uid} may not use the storage helper"),
            },
        )
        .await;
    }

    let mut line = Vec::new();
    let mut reader = BufReader::new(read).take(MAX_REQUEST_BYTES as u64 + 1);
    reader.read_until(b'\n', &mut line).await?;
    if line.len() > MAX_REQUEST_BYTES {
        return write_frame(
            &mut write,
            &Frame::Error {
                code: ErrorCode::InvalidRequest,
                message: "request too large".into(),
            },
        )
        .await;
    }
    let request: Request = match serde_json::from_slice(&line) {
        Ok(r) => r,
        Err(err) => {
            tracing::warn!(uid, error = %err, "rejected malformed request");
            return write_frame(
                &mut write,
                &Frame::Error {
                    code: ErrorCode::InvalidRequest,
                    message: err.to_string(),
                },
            )
            .await;
        }
    };
    let op = request.op();
    tracing::info!(uid, op, request = %summary(&request), "request");

    let cancel = Arc::new(AtomicBool::new(false));
    let (tx, mut rx) = mpsc::unbounded_channel::<(u64, u64)>();
    let worker = {
        let cancel = cancel.clone();
        tokio::task::spawn_blocking(move || {
            let progress = move |done: u64, total: u64| {
                let _ = tx.send((done, total));
                !cancel.load(Ordering::SeqCst)
            };
            service.handle(request, &progress)
        })
    };
    tokio::pin!(worker);
    let result = loop {
        tokio::select! {
            Some((done, total)) = rx.recv() => {
                if write_frame(&mut write, &Frame::Progress { done, total }).await.is_err() {
                    cancel.store(true, Ordering::SeqCst);
                }
            }
            joined = &mut worker => break joined,
        }
    };
    let frame = match result {
        Ok(Ok(reply)) => {
            tracing::info!(uid, op, "done");
            Frame::Ok { reply }
        }
        Ok(Err(err)) => {
            tracing::warn!(uid, op, code = err.code.as_str(), message = %err.message, "failed");
            Frame::Error {
                code: err.code,
                message: err.message,
            }
        }
        Err(join) => {
            tracing::error!(uid, op, error = %join, "operation panicked");
            Frame::Error {
                code: ErrorCode::Backend,
                message: "the helper operation panicked".into(),
            }
        }
    };
    write_frame(&mut write, &frame).await
}

/// The request for the log, without CHAP secrets.
fn summary(request: &Request) -> String {
    match request {
        Request::TargetEnsure {
            name,
            volume,
            initiator,
            chap,
            luns,
        } => format!(
            "target={name} volume={} luns=[{}] initiator={initiator} chap_user={}",
            volume.name,
            luns.iter()
                .map(|l| format!("{}:{}", l.lun, l.volume.name))
                .collect::<Vec<_>>()
                .join(","),
            chap.user()
        ),
        other => serde_json::to_string(other).unwrap_or_default(),
    }
}
