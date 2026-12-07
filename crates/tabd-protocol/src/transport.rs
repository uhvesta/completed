//! Async LSP Content-Length framing reader and serialized single-writer task
//! over generic `AsyncBufRead` / `AsyncWrite`.

use serde::Serialize;
use thiserror::Error;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::messages::{JsonRpcNotification, JsonRpcResponse};

/// Maximum permitted LSP frame payload size (16 MiB).
pub const MAX_LSP_MESSAGE_BYTES: usize = 16 * 1024 * 1024;

/// Errors produced by LSP Content-Length transport framing.
#[derive(Debug, Error)]
pub enum TransportError {
    #[error("transport I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("invalid LSP header line: {0}")]
    InvalidHeader(String),

    #[error("missing Content-Length header in LSP frame")]
    MissingContentLength,

    #[error("LSP frame payload size {size} exceeds limit {max}")]
    PayloadTooLarge { size: usize, max: usize },

    #[error("LSP frame body is not valid UTF-8: {0}")]
    Utf8(#[from] std::str::Utf8Error),

    #[error("JSON serialization error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("LSP writer task channel closed")]
    ChannelClosed,
}

/// Reads a single Content-Length framed JSON-RPC message from `reader`.
///
/// Returns `Ok(None)` on clean EOF before the start of a frame.
pub async fn read_lsp_message<R: AsyncBufRead + Unpin>(
    reader: &mut R,
) -> Result<Option<String>, TransportError> {
    let mut content_length: Option<usize> = None;
    let mut header_line = String::new();
    let mut saw_any_header_line = false;

    loop {
        header_line.clear();
        let n = reader.read_line(&mut header_line).await?;
        if n == 0 {
            if !saw_any_header_line {
                return Ok(None);
            }
            return Err(TransportError::Io(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "EOF while reading LSP headers",
            )));
        }

        saw_any_header_line = true;
        let trimmed = header_line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }

        let (name, value) = trimmed
            .split_once(':')
            .ok_or_else(|| TransportError::InvalidHeader(trimmed.to_owned()))?;

        if name.trim().eq_ignore_ascii_case("content-length") {
            let parsed = value
                .trim()
                .parse::<usize>()
                .map_err(|_| TransportError::InvalidHeader(trimmed.to_owned()))?;
            if parsed > MAX_LSP_MESSAGE_BYTES {
                return Err(TransportError::PayloadTooLarge {
                    size: parsed,
                    max: MAX_LSP_MESSAGE_BYTES,
                });
            }
            content_length = Some(parsed);
        }
    }

    let len = content_length.ok_or(TransportError::MissingContentLength)?;
    let mut body = vec![0u8; len];
    reader.read_exact(&mut body).await?;
    let text = std::str::from_utf8(&body)?.to_owned();
    Ok(Some(text))
}

/// Formats raw JSON bytes into a Content-Length framed LSP packet.
pub fn format_lsp_frame(payload: &[u8]) -> Vec<u8> {
    let header = format!("Content-Length: {}\r\n\r\n", payload.len());
    let mut out = Vec::with_capacity(header.len() + payload.len());
    out.extend_from_slice(header.as_bytes());
    out.extend_from_slice(payload);
    out
}

/// Writes a single Content-Length framed payload to `writer` and flushes.
pub async fn write_lsp_message<W: AsyncWrite + Unpin>(
    writer: &mut W,
    payload: &[u8],
) -> Result<(), TransportError> {
    let frame = format_lsp_frame(payload);
    writer.write_all(&frame).await?;
    writer.flush().await?;
    Ok(())
}

/// Cloneable handle to a single serialized LSP stdout/duplex writer task.
#[derive(Clone)]
pub struct LspWriter {
    tx: mpsc::UnboundedSender<Vec<u8>>,
}

impl LspWriter {
    /// Spawns a dedicated writer task owning `writer` and returns the handle + join handle.
    ///
    /// Dropping all [`LspWriter`] clones drains pending frames, flushes `writer`, and terminates the task.
    pub fn spawn<W: AsyncWrite + Unpin + Send + 'static>(
        mut writer: W,
    ) -> (Self, JoinHandle<Result<(), TransportError>>) {
        let (tx, mut rx) = mpsc::unbounded_channel::<Vec<u8>>();
        let handle = tokio::spawn(async move {
            while let Some(payload) = rx.recv().await {
                let frame = format_lsp_frame(&payload);
                writer.write_all(&frame).await?;
                // Drain any immediately queued frames before flushing to batch syscalls cleanly.
                while let Ok(next_payload) = rx.try_recv() {
                    let next_frame = format_lsp_frame(&next_payload);
                    writer.write_all(&next_frame).await?;
                }
                writer.flush().await?;
            }
            writer.flush().await?;
            let _ = writer.shutdown().await;
            Ok(())
        });
        (Self { tx }, handle)
    }

    /// Queues raw JSON bytes for framed transmission.
    pub fn send_raw(&self, payload: Vec<u8>) -> Result<(), TransportError> {
        self.tx
            .send(payload)
            .map_err(|_| TransportError::ChannelClosed)
    }

    /// Serializes `value` as JSON and queues it for framed transmission.
    pub fn send_json<T: Serialize>(&self, value: &T) -> Result<(), TransportError> {
        let bytes = serde_json::to_vec(value)?;
        self.send_raw(bytes)
    }

    /// Serializes and queues a [`JsonRpcResponse`].
    pub fn send_response(&self, resp: &JsonRpcResponse) -> Result<(), TransportError> {
        self.send_json(resp)
    }

    /// Serializes and queues a [`JsonRpcNotification`].
    pub fn send_notification(&self, notif: &JsonRpcNotification) -> Result<(), TransportError> {
        self.send_json(notif)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{duplex, BufReader};

    #[tokio::test]
    async fn duplex_roundtrip_multiple_messages_and_eof() {
        let (client_read, server_write) = duplex(8192);
        let (server_read, mut client_write) = duplex(8192);

        let (writer, writer_task) = LspWriter::spawn(server_write);
        writer
            .send_json(&serde_json::json!({ "jsonrpc": "2.0", "id": 1, "method": "ping" }))
            .unwrap();
        writer
            .send_json(&serde_json::json!({ "jsonrpc": "2.0", "method": "note", "params": { "a": "🦀" } }))
            .unwrap();
        drop(writer);
        writer_task.await.unwrap().unwrap();

        let mut cr = BufReader::new(client_read);
        let m1 = read_lsp_message(&mut cr).await.unwrap().unwrap();
        assert!(m1.contains("\"ping\""));
        let m2 = read_lsp_message(&mut cr).await.unwrap().unwrap();
        assert!(m2.contains("🦀"));
        assert!(read_lsp_message(&mut cr).await.unwrap().is_none());

        // Also test client -> server framing with Content-Type header and LF-only endings
        let body = r#"{"jsonrpc":"2.0","method":"exit"}"#;
        let raw = format!(
            "Content-Type: application/vscode-jsonrpc; charset=utf-8\nContent-Length: {}\n\n{}",
            body.len(),
            body
        );
        client_write.write_all(raw.as_bytes()).await.unwrap();
        drop(client_write);

        let mut sr = BufReader::new(server_read);
        let got = read_lsp_message(&mut sr).await.unwrap().unwrap();
        assert_eq!(got, body);
        assert!(read_lsp_message(&mut sr).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn rejects_missing_content_length_and_oversized_frame() {
        let data = b"Content-Type: text/plain\r\n\r\n{}";
        let mut r = BufReader::new(&data[..]);
        assert!(matches!(
            read_lsp_message(&mut r).await,
            Err(TransportError::MissingContentLength)
        ));

        let big = format!("Content-Length: {}\r\n\r\n", MAX_LSP_MESSAGE_BYTES + 1);
        let mut r2 = BufReader::new(big.as_bytes());
        assert!(matches!(
            read_lsp_message(&mut r2).await,
            Err(TransportError::PayloadTooLarge { .. })
        ));
    }
}
