//! Newline-delimited JSON-RPC over a user-only Unix socket.

use std::fs::{self, Metadata};
use std::io::ErrorKind;
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Result, ensure};
use erythro_protocol::{RpcRequest, RpcResponse};
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{Mutex, Notify};
use tokio::task::JoinSet;
use tokio::time::timeout;

use crate::server::Coordinator;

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

async fn connection(stream: UnixStream, daemon: Arc<Coordinator>, stop: Arc<Notify>) -> Result<()> {
    const MAX_FRAME: u64 = 4 * 1024 * 1024;
    let (read, write) = stream.into_split();
    let mut read = BufReader::new(read);
    let write = Arc::new(Mutex::new(write));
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
        let write = write.clone();
        let stop = stop.clone();
        requests.spawn(async move {
            let (response, shutdown) = handle(&daemon, &bytes).await;
            if let Some(response) = response
                && let Ok(mut payload) = serde_json::to_vec(&response)
            {
                payload.push(b'\n');
                let _ = timeout(Duration::from_secs(5), async {
                    write.lock().await.write_all(&payload).await
                })
                .await;
            }
            // Wake the accept loop only after the shutdown acknowledgement.
            if shutdown {
                stop.notify_one();
            }
        });
    }
    // A client may half-close its request stream before reading the replies.
    while requests.join_next().await.is_some() {}
    Ok(())
}

async fn handle(daemon: &Arc<Coordinator>, bytes: &[u8]) -> (Option<RpcResponse>, bool) {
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
