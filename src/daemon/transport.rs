//! Newline-delimited JSON-RPC over a user-only Unix socket.

use std::fs::{self, Metadata};
use std::io::ErrorKind;
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use crate::protocol::{RpcRequest, RpcResponse};
use anyhow::{Result, ensure};
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::unix::OwnedReadHalf;
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{Notify, mpsc};
use tokio::task::JoinSet;
use tokio::time::timeout;

use crate::daemon::server::Coordinator;

struct SocketFile {
    path: PathBuf,
    metadata: Metadata,
}

impl SocketFile {
    fn inspect(path: &Path) -> Result<Self> {
        let metadata = fs::symlink_metadata(path)?;
        ensure!(
            metadata.file_type().is_socket(),
            "{} is not a socket",
            path.display()
        );
        Ok(Self {
            path: path.to_owned(),
            metadata,
        })
    }

    fn remove(&self) -> Result<()> {
        let current = fs::symlink_metadata(&self.path)?;
        ensure!(
            current.ino() == self.metadata.ino() && current.dev() == self.metadata.dev(),
            "socket was replaced"
        );
        fs::remove_file(&self.path)?;
        Ok(())
    }
}

struct BoundSocket(SocketFile);

impl Drop for BoundSocket {
    fn drop(&mut self) {
        // Never unlink a replacement listener or a user file on shutdown.
        let _ = self.0.remove();
    }
}

async fn bind(path: &Path) -> Result<(UnixListener, BoundSocket)> {
    if let Some(parent) = path.parent() {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(parent)?;
    }
    let listener = match UnixListener::bind(path) {
        Ok(listener) => listener,
        Err(err) if err.kind() == ErrorKind::AddrInUse => {
            let existing = SocketFile::inspect(path)?;
            match UnixStream::connect(path).await {
                Err(e) if e.kind() == ErrorKind::ConnectionRefused => existing.remove()?,
                Err(e) => return Err(e.into()),
                Ok(_) => return Err(err.into()),
            }
            UnixListener::bind(path)?
        }
        Err(err) => return Err(err.into()),
    };
    let guard = BoundSocket(SocketFile::inspect(path)?);
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    Ok((listener, guard))
}

pub(crate) async fn serve(
    daemon: Arc<Coordinator>,
    path: &Path,
    shutdown: impl Future<Output = ()>,
) -> Result<()> {
    let (listener, socket) = bind(path).await?;
    let owner = socket.0.metadata.uid();
    let mut tasks = JoinSet::new();
    let stop = Arc::new(Notify::new());
    tasks.spawn(daemon.clone().maintain());
    tokio::pin!(shutdown);
    let result = loop {
        tokio::select! {
            _ = &mut shutdown => break Ok(()),
            _ = stop.notified() => break Ok(()),
            Some(joined) = tasks.join_next(), if !tasks.is_empty() => {
                if let Err(error) = joined {
                    tracing::warn!(%error, "daemon task failed");
                }
            }
            incoming = listener.accept() => {
                let stream = match incoming {
                    Ok((stream, _)) => stream,
                    Err(err) if err.kind() == ErrorKind::Interrupted => continue,
                    Err(err) => break Err(err.into()),
                };
                // Also cover clients that connected between bind and chmod.
                if !stream.peer_cred().is_ok_and(|cred| cred.uid() == owner) {
                    continue;
                }
                let daemon = daemon.clone();
                let stop = stop.clone();
                tasks.spawn(async move {
                    if let Err(error) = connection(stream, daemon, stop).await {
                        tracing::debug!(%error, "client disconnected");
                    }
                });
            }
        }
    };
    tasks.shutdown().await;
    daemon.shutdown().await;
    result
}

type Reply = (Option<RpcResponse>, bool);

async fn connection(stream: UnixStream, daemon: Arc<Coordinator>, stop: Arc<Notify>) -> Result<()> {
    let (read, write) = stream.into_split();
    let (tx, rx) = mpsc::channel(1);
    // One writer owns the socket. On a partial write, try_join! drops the
    // reader and all pending requests before another frame can be written.
    tokio::try_join!(
        read_requests(read, daemon, tx),
        write_replies(write, rx, &stop, Duration::from_secs(5))
    )?;
    Ok(())
}

async fn write_replies(
    mut write: impl AsyncWrite + Unpin,
    mut replies: mpsc::Receiver<Reply>,
    stop: &Notify,
    write_timeout: Duration,
) -> Result<()> {
    while let Some((response, shutdown)) = replies.recv().await {
        if let Some(response) = response {
            let mut payload = serde_json::to_vec(&response)?;
            payload.push(b'\n');
            timeout(write_timeout, write.write_all(&payload)).await??;
        }
        // Wake the accept loop only after the shutdown acknowledgement.
        if shutdown {
            stop.notify_one();
        }
    }
    Ok(())
}

async fn read_requests(
    read: OwnedReadHalf,
    daemon: Arc<Coordinator>,
    replies: mpsc::Sender<Reply>,
) -> Result<()> {
    const MAX_FRAME: u64 = 4 * 1024 * 1024;
    let mut read = BufReader::new(read);
    let mut requests = JoinSet::new();
    loop {
        // Permit job.cancel and shutdown on the same connection as a long pull.
        while requests.try_join_next().is_some() {}
        if requests.len() >= 32 {
            requests.join_next().await;
        }
        let mut bytes = vec![];
        let n = (&mut read)
            .take(MAX_FRAME)
            .read_until(b'\n', &mut bytes)
            .await?;
        if n == 0 {
            break;
        }
        ensure!(n < MAX_FRAME as usize, "RPC frame too large");
        let daemon = daemon.clone();
        let replies = replies.clone();
        requests.spawn(async move {
            let _ = replies.send(handle(&daemon, &bytes).await).await;
        });
    }
    // A client may half-close its request stream before reading the replies.
    while requests.join_next().await.is_some() {}
    Ok(())
}

async fn handle(daemon: &Arc<Coordinator>, bytes: &[u8]) -> Reply {
    let Ok(mut value) = serde_json::from_slice::<Value>(bytes) else {
        return (
            Some(RpcResponse::err(Value::Null, -32700, "parse error")),
            false,
        );
    };
    let notification = value.as_object().is_some_and(|obj| !obj.contains_key("id"));
    if notification {
        value["id"] = Value::Null;
    }
    let Ok(request) = serde_json::from_value::<RpcRequest>(value) else {
        return (
            Some(RpcResponse::err(Value::Null, -32600, "invalid request")),
            false,
        );
    };
    if request.jsonrpc != "2.0"
        || matches!(
            request.id,
            Value::Bool(_) | Value::Array(_) | Value::Object(_)
        )
    {
        return (
            Some(RpcResponse::err(Value::Null, -32600, "invalid request")),
            false,
        );
    }
    let shutdown = request.method == "daemon.shutdown";
    let response = daemon.dispatch(request).await;
    (if notification { None } else { Some(response) }, shutdown)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn replies() -> mpsc::Receiver<Reply> {
        let (tx, rx) = mpsc::channel(2);
        for id in 1..=2 {
            let reply = RpcResponse::ok(id.into(), Value::Null);
            tx.try_send((Some(reply), false)).unwrap();
        }
        rx
    }

    #[tokio::test]
    async fn partial_write_times_out_and_closes_the_stream() {
        // The peer accepts exactly one byte, then stops reading.
        let (mut peer, write) = tokio::io::duplex(1);
        let error = write_replies(write, replies(), &Notify::new(), Duration::ZERO)
            .await
            .unwrap_err();
        assert!(error.is::<tokio::time::error::Elapsed>());
        let mut bytes = Vec::new();
        peer.read_to_end(&mut bytes).await.unwrap();
        assert_eq!(bytes, b"{");
    }

    #[tokio::test]
    async fn write_error_terminates_the_writer() {
        let (peer, write) = tokio::io::duplex(1);
        drop(peer);
        let error = write_replies(write, replies(), &Notify::new(), Duration::from_secs(5))
            .await
            .unwrap_err();
        assert!(error.is::<std::io::Error>());
    }
}
