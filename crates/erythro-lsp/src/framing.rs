//! LSP uses byte lengths and CRLF headers, not the daemon's newline framing.

use std::io::{self, ErrorKind};

use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};

const MAX_HEADERS: u64 = 16 * 1024;
const MAX_BODY: usize = 64 * 1024 * 1024;

pub async fn read_frame<R: AsyncRead + Unpin>(reader: &mut BufReader<R>) -> io::Result<Value> {
    let mut headers = reader.take(MAX_HEADERS);
    let mut length = None;
    let mut line = String::new();
    loop {
        line.clear();
        if headers.read_line(&mut line).await? == 0 {
            return Err(io::Error::new(
                ErrorKind::UnexpectedEof,
                "LSP header truncated",
            ));
        }
        if headers.limit() == 0 {
            return Err(io::Error::new(
                ErrorKind::InvalidData,
                "LSP header too large",
            ));
        }
        if line == "\r\n" || line == "\n" {
            break;
        }
        let (name, value) = line
            .split_once(':')
            .ok_or_else(|| io::Error::new(ErrorKind::InvalidData, "malformed LSP header"))?;
        if name.trim().eq_ignore_ascii_case("content-length") {
            if length.is_some() {
                return Err(io::Error::new(
                    ErrorKind::InvalidData,
                    "duplicate Content-Length",
                ));
            }
            length = value
                .trim()
                .parse::<usize>()
                .ok()
                .filter(|n| (1..=MAX_BODY).contains(n));
            if length.is_none() {
                return Err(io::Error::new(
                    ErrorKind::InvalidData,
                    "invalid Content-Length",
                ));
            }
        }
    }
    let size =
        length.ok_or_else(|| io::Error::new(ErrorKind::InvalidData, "missing Content-Length"))?;
    let mut body = vec![0; size];
    reader.read_exact(&mut body).await?;
    serde_json::from_slice(&body).map_err(|e| io::Error::new(ErrorKind::InvalidData, e))
}

pub async fn write_frame<W: AsyncWrite + Unpin>(writer: &mut W, msg: &Value) -> io::Result<()> {
    let body = serde_json::to_vec(msg)?;
    let header = format!("Content-Length: {}\r\n\r\n", body.len());
    writer.write_all(header.as_bytes()).await?;
    writer.write_all(&body).await?;
    writer.flush().await
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn frames_use_bytes_and_leave_the_next_header_intact() {
        let msg = json!({"text":"🦀\ntext"});
        let mut bytes = b"Content-Type: application/vscode-jsonrpc; charset=utf-8\r\ncontent-Length: 2\r\n\r\n{}".to_vec();
        write_frame(&mut bytes, &msg).await.unwrap();
        let mut reader = BufReader::with_capacity(3, bytes.as_slice());
        assert_eq!(read_frame(&mut reader).await.unwrap(), json!({}));
        assert_eq!(read_frame(&mut reader).await.unwrap(), msg);
        assert_eq!(
            read_frame(&mut reader).await.unwrap_err().kind(),
            ErrorKind::UnexpectedEof
        );
    }

    #[tokio::test]
    async fn rejects_invalid_or_partial_messages() {
        for header in [
            "Bad header\r\n",
            "Other: ok\r\n\r\n",
            "Content-Length: 999999999\r\n\r\n",
            "Content-Length: ?\r\n\r\n",
            "Content-Length: 2\r\nContent-Length: 2\r\n\r\n{}",
            "Content-Length: 2\r\n\r\n!!",
        ] {
            let mut reader = BufReader::new(header.as_bytes());
            assert_eq!(
                read_frame(&mut reader).await.unwrap_err().kind(),
                ErrorKind::InvalidData
            );
        }
        let mut reader = BufReader::new(&b"Content-Length: 8\r\n\r\n{}"[..]);
        assert_eq!(
            read_frame(&mut reader).await.unwrap_err().kind(),
            ErrorKind::UnexpectedEof
        );
    }

    #[tokio::test]
    async fn closed_peer_returns_broken_pipe() {
        let (mut tx, rx) = tokio::io::duplex(16);
        drop(rx);
        assert_eq!(
            write_frame(&mut tx, &json!({})).await.unwrap_err().kind(),
            ErrorKind::BrokenPipe
        );
    }
}
