//! One request per Unix connection. Never replay a request after writing it:
//! a lost reply is not proof that a test, cancellation or trust change failed.
use std::env;
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use crate::protocol::{CAPTURED_ENV_KEYS, ClientContext, RpcError, RpcRequest, RpcResponse};
use serde::Serialize;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::process::Command;
use tokio::time::{sleep, timeout};

const IO_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_REPLY_BYTES: usize = 16 * 1024 * 1024;

pub fn capture_client_context(root: Option<PathBuf>) -> io::Result<ClientContext> {
    let cwd = env::current_dir()?;
    Ok(ClientContext {
        // The daemon may have been started from a different worktree.
        root: root.map(|path| cwd.join(path)),
        cwd: Some(cwd),
        env: env::vars()
            .filter(|(key, _)| CAPTURED_ENV_KEYS.contains(&key.as_str()))
            .collect(),
    })
}

pub fn request(method: &str, params: impl Serialize) -> anyhow::Result<RpcRequest> {
    Ok(RpcRequest::new(1, method, serde_json::to_value(params)?))
}

fn unavailable(detail: impl ToString) -> RpcError {
    RpcError {
        code: -32000,
        message: "daemon_unavailable".into(),
        data: Some(json!({"detail": detail.to_string()})),
    }
}

fn rpc_failure(err: io::Error) -> RpcError {
    RpcError {
        code: -32001,
        message: format!("daemon RPC failed: {err}"),
        data: None,
    }
}

async fn connect(socket: &Path) -> io::Result<UnixStream> {
    timeout(IO_TIMEOUT, UnixStream::connect(socket))
        .await
        .map_err(|_| io::Error::new(ErrorKind::TimedOut, "timed out connecting to daemon"))?
}

fn reply_timeout(req: &RpcRequest) -> Duration {
    // Allow a cold build or analyzer startup, plus time for the daemon to
    // return its own timeout verdict. Unbounded test/verify runs get a wider
    // default socket cap so large cold builds finish cleanly.
    let explicit = req.params["wait_ms"]
        .as_u64()
        .max(req.params["timeout_ms"].as_u64());
    let ms = match explicit {
        Some(ms) => ms.saturating_add(30_000).clamp(120_000, 900_000),
        None if matches!(req.method.as_str(), "tests.run" | "verify.run") => 600_000,
        None => 120_000,
    };
    Duration::from_millis(ms)
}

async fn read_reply(stream: UnixStream, budget: Duration) -> io::Result<RpcResponse> {
    // Bound the whole frame (including the newline), not each individual read.
    let mut reader = BufReader::new(stream.take(MAX_REPLY_BYTES as u64));
    let mut line = Vec::new();
    let n = timeout(budget, reader.read_until(b'\n', &mut line))
        .await
        .map_err(|_| io::Error::new(ErrorKind::TimedOut, "timed out waiting for daemon reply"))??;
    if !line.ends_with(b"\n") {
        if n == MAX_REPLY_BYTES {
            return Err(io::Error::new(
                ErrorKind::InvalidData,
                format!("daemon reply exceeds the {MAX_REPLY_BYTES}-byte frame limit"),
            ));
        }
        return Err(io::Error::new(
            ErrorKind::UnexpectedEof,
            "incomplete daemon reply",
        ));
    }
    Ok(serde_json::from_slice(&line)?)
}

async fn exchange(mut stream: UnixStream, req: &RpcRequest) -> io::Result<RpcResponse> {
    let mut payload = serde_json::to_vec(req)?;
    payload.push(b'\n');
    timeout(IO_TIMEOUT, async {
        stream.write_all(&payload).await?;
        stream.flush().await
    })
    .await
    .map_err(|_| io::Error::new(ErrorKind::TimedOut, "timed out writing daemon request"))??;
    let reply = read_reply(stream, reply_timeout(req)).await?;
    if reply.jsonrpc != "2.0"
        || reply.id != req.id
        || reply.result.is_some() == reply.error.is_some()
    {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            "invalid daemon reply",
        ));
    }
    Ok(reply)
}

fn not_running(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        ErrorKind::NotFound | ErrorKind::ConnectionRefused
    )
}

async fn start_daemon(socket: &Path) -> io::Result<UnixStream> {
    let mut child = Command::new(env::current_exe()?)
        .args(["daemon", "start", "--socket"])
        .arg(socket)
        .process_group(0)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    // In a long-lived MCP server, reap the child even if another client stops it.
    tokio::spawn(async move { child.wait().await });

    let ping = RpcRequest::new(0, "daemon.ping", json!({}));
    let mut delay = Duration::from_millis(10);
    loop {
        match connect(socket).await {
            Ok(stream) => {
                let response = exchange(stream, &ping).await?;
                if response.result.as_ref().is_some_and(|r| r["ok"] == true) {
                    return connect(socket).await;
                }
                return Err(io::Error::new(
                    ErrorKind::InvalidData,
                    "daemon did not acknowledge startup ping",
                ));
            }
            Err(err) if not_running(&err) => {}
            Err(err) => return Err(err),
        }
        sleep(delay).await;
        delay = (delay * 2).min(Duration::from_millis(250));
    }
}

pub async fn call(socket: &Path, req: &RpcRequest) -> Result<Value, RpcError> {
    let stream = match connect(socket).await {
        Ok(stream) => stream,
        // Status and stop must not create the very daemon they are probing.
        Err(err) if not_running(&err) && !req.method.starts_with("daemon.") => {
            timeout(Duration::from_secs(5), start_daemon(socket))
                .await
                .map_err(|_| unavailable("daemon did not become ready within 5 seconds"))?
                .map_err(rpc_failure)?
        }
        Err(err) if not_running(&err) => return Err(unavailable(err)),
        Err(err) => return Err(rpc_failure(err)),
    };
    let reply = exchange(stream, req).await.map_err(rpc_failure)?;
    if let Some(error) = reply.error {
        return Err(error);
    }
    Ok(reply.result.expect("validated daemon reply"))
}

/// Best-effort read from an existing daemon. Observing a request must never
/// start a second daemon while the first one is still coming up.
pub async fn probe(socket: &Path, req: &RpcRequest) -> Option<Value> {
    let stream = connect(socket).await.ok()?;
    exchange(stream, req).await.ok()?.result
}

/// Probe an existing daemon without starting one. Older daemons report only a PID.
pub async fn ping_info(socket: &Path) -> Option<(u64, Option<String>, Option<u64>)> {
    let ping = RpcRequest::new(1, "daemon.ping", json!({}));
    let reply = timeout(Duration::from_secs(1), probe(socket, &ping))
        .await
        .ok()??;
    if reply["ok"] != true {
        return None;
    }
    Some((
        reply["pid"].as_u64()?,
        reply["version"].as_str().map(str::to_owned),
        reply["protocol"].as_u64(),
    ))
}

/// Share the verdict between the CLI exit code and MCP's isError. In
/// particular a timeout with no diagnostics is not a successful L2 check.
pub fn succeeded(req: &RpcRequest, result: &Value) -> bool {
    match req.method.as_str() {
        "diagnostics.get" => {
            result["status"] == "ok"
                && result["build_error"].is_null()
                && result["summary"]["errors"] == 0
                && result["requested_revision"].is_u64()
                && result["requested_revision"] == result["current_revision"]
                && ((result["source"] == "L2" && result["authoritative"] == true)
                    || (req.params["min_level"] == "L1" && result["source"] == "L1"))
        }
        "tests.run" => tests_succeeded(result),
        // No targets means nothing was verified, not a passing run.
        "verify.run" => {
            result["status"] == "passed"
                && result["build_error"].is_null()
                && result["summary"]["failed"] == 0
        }
        _ => true,
    }
}

/// Also used for the compact `ok` flag. Neither partial runs nor unmatched
/// filters count as a verified pass.
pub fn tests_succeeded(result: &Value) -> bool {
    result["complete"] == true
        && result["no_matches"] != true
        && result["build_error"].is_null()
        && result["summary"]["failed"] == 0
        && result["summary"]["timed_out"] == 0
        && result["tests"].as_array().is_none_or(|cases| {
            cases
                .iter()
                .all(|case| matches!(case["status"].as_str(), Some("passed" | "skipped")))
        })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::net::UnixListener;

    pub struct MockDaemon {
        pub socket: PathBuf,
        listener: UnixListener,
    }

    impl MockDaemon {
        pub fn new() -> Self {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let id = NEXT.fetch_add(1, Ordering::Relaxed);
            let socket = env::temp_dir().join(format!("ec-{}-{id}", std::process::id()));
            let listener = UnixListener::bind(&socket).unwrap();
            Self { socket, listener }
        }

        pub async fn accept_request(&self) -> (UnixStream, RpcRequest) {
            let (stream, _) = self.listener.accept().await.unwrap();
            let mut reader = BufReader::new(stream);
            let mut line = String::new();
            reader.read_line(&mut line).await.unwrap();
            (reader.into_inner(), serde_json::from_str(&line).unwrap())
        }
    }

    impl Drop for MockDaemon {
        fn drop(&mut self) {
            std::fs::remove_file(&self.socket).unwrap();
        }
    }

    #[test]
    fn captures_only_present_build_variables_and_resolves_root_in_client_cwd() {
        let ctx = capture_client_context(Some("project".into())).unwrap();
        let cwd = env::current_dir().unwrap();
        assert_eq!(ctx.root, Some(cwd.join("project")));
        assert_eq!(ctx.cwd, Some(cwd));
        assert!(capture_client_context(None).unwrap().root.is_none());
        assert!(
            ctx.env
                .keys()
                .all(|k| CAPTURED_ENV_KEYS.contains(&k.as_str()))
        );
        for &key in CAPTURED_ENV_KEYS {
            assert!(ctx.env.get(key) == env::var(key).ok().as_ref(), "{key}");
        }
    }

    #[tokio::test]
    async fn exchanges_one_json_line_and_checks_the_reply_id() {
        for id in [1, 2] {
            let (a, b) = UnixStream::pair().unwrap();
            let req = RpcRequest::new(1, "daemon.ping", json!({}));
            let server = async {
                let mut b = BufReader::new(b);
                let mut line = String::new();
                b.read_line(&mut line).await.unwrap();
                assert_eq!(line, format!("{}\n", serde_json::to_string(&req).unwrap()));
                let response = json!({"id":id,"jsonrpc":"2.0","result":{"ok":true}});
                b.get_mut()
                    .write_all(format!("{response}\n").as_bytes())
                    .await
                    .unwrap();
            };
            let (response, ()) = tokio::join!(exchange(a, &req), server);
            assert_eq!(response.is_ok(), id == 1);
        }
    }

    #[test]
    fn reply_budget_adds_headroom_and_bounds_extreme_timeouts() {
        for (method, params, expected_secs) in [
            ("diagnostics.get", json!({}), 120),
            ("diagnostics.get", json!({"wait_ms":10}), 120),
            ("diagnostics.get", json!({"wait_ms":150_000}), 180),
            ("tests.run", json!({}), 600),
            ("tests.run", json!({"timeout_ms":null}), 600),
            ("verify.run", json!({}), 600),
            ("tests.run", json!({"timeout_ms":10}), 120),
            ("tests.run", json!({"timeout_ms":600_000}), 630),
            ("tests.run", json!({"timeout_ms":u64::MAX}), 900),
        ] {
            let req = RpcRequest::new(1, method, params);
            assert_eq!(
                reply_timeout(&req),
                Duration::from_secs(expected_secs),
                "{method} {}",
                req.params
            );
        }
    }

    #[tokio::test]
    async fn stalled_partial_reply_times_out_without_waiting_for_eof() {
        let daemon = MockDaemon::new();
        let stream = connect(&daemon.socket).await.unwrap();
        let (mut peer, _) = daemon.listener.accept().await.unwrap();
        peer.write_all(b"{").await.unwrap();
        let error = timeout(
            Duration::from_secs(5),
            read_reply(stream, Duration::from_millis(20)),
        )
        .await
        .unwrap()
        .unwrap_err();
        assert_eq!(error.kind(), ErrorKind::TimedOut);
    }

    #[tokio::test]
    async fn oversized_reply_fails_without_a_newline_or_replaying_the_request() {
        let daemon = MockDaemon::new();
        let req = RpcRequest::new(1, "tests.run", json!({}));
        let server = async {
            let (mut stream, request) = daemon.accept_request().await;
            assert_eq!(request.method, req.method);
            let mut frame = tokio::io::repeat(b'x').take(MAX_REPLY_BYTES as u64);
            tokio::io::copy(&mut frame, &mut stream).await.unwrap();
            // Keep the connection open so a client waiting for EOF would hang.
            stream
        };
        let (result, _peer) = timeout(Duration::from_secs(5), async {
            tokio::join!(call(&daemon.socket, &req), server)
        })
        .await
        .unwrap();
        let error = result.unwrap_err();
        assert_eq!(error.code, -32001);
        assert!(error.message.contains("frame limit"), "{}", error.message);
    }

    #[test]
    fn rejects_provisional_l2_replies_and_incomplete_or_failed_tests() {
        let mut check = RpcRequest::new(1, "diagnostics.get", json!({}));
        let mut reply = json!({"status":"ok","source":"L1","authoritative":false,"summary":{"errors":0},
                               "requested_revision":1,"current_revision":1});
        assert!(!succeeded(&check, &reply));
        check.params["min_level"] = json!("L1");
        assert!(succeeded(&check, &reply));
        reply["current_revision"] = json!(2);
        assert!(!succeeded(&check, &reply));
        let test = RpcRequest::new(1, "tests.run", json!({}));
        let mut run = json!({"complete":false,"summary":{"failed":0,"timed_out":0}});
        assert!(!succeeded(&test, &run));
        run["complete"] = json!(true);
        assert!(succeeded(&test, &run));
        run["summary"]["failed"] = json!(1);
        assert!(!succeeded(&test, &run));
    }
}
