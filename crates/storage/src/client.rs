//! Unix-socket client for `diskora-helper`.

use std::path::PathBuf;
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;

use crate::protocol::{Frame, Reply, Request};
use crate::{BoxFuture, CallOptions, Storage, StorageError};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// How often a waiting call re-checks its cancellation flag.
const CANCEL_POLL: Duration = Duration::from_millis(250);
/// Longest a quick operation may stay silent. Data operations send progress
/// frames, which reset this.
const IDLE_TIMEOUT: Duration = Duration::from_secs(120);

pub struct HelperClient {
    socket: PathBuf,
}

impl HelperClient {
    pub fn new(socket: impl Into<PathBuf>) -> Self {
        Self {
            socket: socket.into(),
        }
    }

    async fn exchange(
        &self,
        request: Request,
        options: CallOptions,
    ) -> Result<Reply, StorageError> {
        let op = request.op();
        let stream = tokio::time::timeout(CONNECT_TIMEOUT, UnixStream::connect(&self.socket))
            .await
            .map_err(|_| {
                StorageError::Unavailable(format!("{}: connect timed out", self.socket.display()))
            })?
            .map_err(|e| StorageError::Unavailable(format!("{}: {e}", self.socket.display())))?;
        let (read, mut write) = stream.into_split();
        let mut line =
            serde_json::to_vec(&request).map_err(|e| StorageError::Protocol(e.to_string()))?;
        line.push(b'\n');
        write
            .write_all(&line)
            .await
            .map_err(|e| StorageError::Unavailable(e.to_string()))?;

        let mut lines = BufReader::new(read).lines();
        let mut idle = Duration::ZERO;
        loop {
            if options.cancelled() {
                // Dropping the connection tells the helper to stop.
                return Err(StorageError::Cancelled);
            }
            let next = match tokio::time::timeout(CANCEL_POLL, lines.next_line()).await {
                Err(_) => {
                    idle += CANCEL_POLL;
                    if idle >= IDLE_TIMEOUT {
                        return Err(StorageError::Unavailable(format!(
                            "{op}: helper stopped responding"
                        )));
                    }
                    continue;
                }
                Ok(next) => next,
            };
            idle = Duration::ZERO;
            let text = next
                .map_err(|e| StorageError::Unavailable(e.to_string()))?
                .ok_or_else(|| {
                    StorageError::Unavailable(format!("{op}: helper closed the connection"))
                })?;
            let frame: Frame = serde_json::from_str(&text)
                .map_err(|e| StorageError::Protocol(format!("{op}: {e}")))?;
            match frame {
                Frame::Progress { done, total } => options.report(done, total),
                Frame::Ok { reply } => return Ok(reply),
                Frame::Error { code, message } => {
                    return Err(StorageError::Remote { op, code, message })
                }
            }
        }
    }
}

impl Storage for HelperClient {
    fn call(
        &self,
        request: Request,
        options: CallOptions,
    ) -> BoxFuture<'_, Result<Reply, StorageError>> {
        Box::pin(self.exchange(request, options))
    }
}
