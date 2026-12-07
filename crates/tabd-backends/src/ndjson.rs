//! Incremental NDJSON (newline-delimited JSON) parser and cancellation-aware stream driver.

use bytes::Bytes;
use futures_core::Stream;
use tokio::io::AsyncRead;
use tokio_util::sync::CancellationToken;

use crate::adapter::{BackendError, StreamBox, StreamEvent};
use crate::sse::{
    drive_framed_stream, reader_to_byte_stream, FrameDecoder, FrameHandler, LineSplitter,
};

/// Incremental NDJSON line decoder handling chunk-split lines and split UTF-8 sequences.
#[derive(Debug, Default)]
pub struct NdjsonDecoder {
    splitter: LineSplitter,
}

impl NdjsonDecoder {
    /// Creates a new `NdjsonDecoder`.
    pub fn new() -> Self {
        Self::default()
    }

    /// Feeds raw bytes into the decoder and returns non-empty trimmed JSON lines.
    pub fn push_bytes(&mut self, bytes: &[u8]) -> Result<Vec<String>, BackendError> {
        let lines = self.splitter.push_bytes(bytes)?;
        Ok(lines
            .into_iter()
            .filter_map(|l| {
                let trimmed = l.trim();
                if trimmed.is_empty() {
                    None
                } else {
                    Some(trimmed.to_owned())
                }
            })
            .collect())
    }

    /// Flushes any trailing non-empty line at EOF.
    pub fn finish(&mut self) -> Result<Option<String>, BackendError> {
        Ok(self.splitter.finish()?.and_then(|l| {
            let trimmed = l.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_owned())
            }
        }))
    }
}

impl FrameDecoder for NdjsonDecoder {
    type Frame = String;

    fn push_bytes(&mut self, bytes: &[u8]) -> Result<Vec<Self::Frame>, BackendError> {
        NdjsonDecoder::push_bytes(self, bytes)
    }

    fn finish(&mut self) -> Result<Option<Self::Frame>, BackendError> {
        NdjsonDecoder::finish(self)
    }
}

/// Callback interface mapping decoded NDJSON lines into [`StreamEvent`]s.
pub trait NdjsonMapper: Send {
    /// Converts a single non-empty NDJSON line into zero or more [`StreamEvent`]s.
    fn on_line(&mut self, line: &str) -> Result<Vec<StreamEvent>, BackendError>;

    /// Invoked once when the NDJSON stream reaches EOF.
    fn on_eof(&mut self) -> Result<Vec<StreamEvent>, BackendError> {
        Ok(Vec::new())
    }
}

impl<F> NdjsonMapper for F
where
    F: FnMut(&str) -> Result<Vec<StreamEvent>, BackendError> + Send,
{
    fn on_line(&mut self, line: &str) -> Result<Vec<StreamEvent>, BackendError> {
        self(line)
    }
}

struct NdjsonHandlerAdapter<M>(M);

impl<M: NdjsonMapper> FrameHandler<String> for NdjsonHandlerAdapter<M> {
    fn on_frame(&mut self, frame: String) -> Result<Vec<StreamEvent>, BackendError> {
        self.0.on_line(&frame)
    }

    fn on_eof(&mut self) -> Result<Vec<StreamEvent>, BackendError> {
        self.0.on_eof()
    }
}

/// Parses an arbitrary [`Stream`] of byte chunks as NDJSON into a [`StreamBox`].
pub fn ndjson_stream<S, E, M>(bytes_stream: S, cancel: CancellationToken, mapper: M) -> StreamBox
where
    S: Stream<Item = Result<Bytes, E>> + Send + 'static,
    E: Into<BackendError> + Send + 'static,
    M: NdjsonMapper + 'static,
{
    drive_framed_stream(
        bytes_stream,
        cancel,
        NdjsonDecoder::new(),
        NdjsonHandlerAdapter(mapper),
    )
}

/// Parses an [`AsyncRead`] byte source as NDJSON into a [`StreamBox`].
pub fn ndjson_stream_from_reader<R, M>(
    reader: R,
    cancel: CancellationToken,
    mapper: M,
) -> StreamBox
where
    R: AsyncRead + Send + Unpin + 'static,
    M: NdjsonMapper + 'static,
{
    ndjson_stream(reader_to_byte_stream(reader), cancel, mapper)
}

/// Parses a `reqwest::Response` body as NDJSON into a [`StreamBox`].
pub fn ndjson_stream_from_response<M>(
    resp: reqwest::Response,
    cancel: CancellationToken,
    mapper: M,
) -> StreamBox
where
    M: NdjsonMapper + 'static,
{
    ndjson_stream(resp.bytes_stream(), cancel, mapper)
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::StreamExt;
    use serde_json::Value;
    use tabd_core::{FinishReason, TokenUsage};
    use tokio::io::AsyncWriteExt;

    #[test]
    fn ndjson_decoder_handles_split_utf8_crlf_and_trailing_line() {
        let mut decoder = NdjsonDecoder::new();
        // Split right inside 4-byte UTF-8 sequence "🚀" = [0xF0, 0x9F, 0x9A, 0x80]
        let raw = b"{\"text\":\"go \xF0\x9F\x9A\x80\"}\r\n\r\n{\"done\":true}";
        let split = raw.iter().position(|&b| b == 0xF0).unwrap() + 1;

        let mut lines = Vec::new();
        lines.extend(decoder.push_bytes(&raw[..split]).unwrap());
        lines.extend(decoder.push_bytes(&raw[split..]).unwrap());
        if let Some(tail) = decoder.finish().unwrap() {
            lines.push(tail);
        }

        assert_eq!(lines.len(), 2);
        let v0: Value = serde_json::from_str(&lines[0]).unwrap();
        let v1: Value = serde_json::from_str(&lines[1]).unwrap();
        assert_eq!(v0["text"], "go 🚀");
        assert_eq!(v1["done"], true);
    }

    #[tokio::test]
    async fn ndjson_stream_respects_cancellation() {
        let (mut writer, reader) = tokio::io::duplex(256);
        let cancel = CancellationToken::new();
        let cancel_trigger = cancel.clone();

        let mut stream = ndjson_stream_from_reader(reader, cancel, |line: &str| {
            let v: Value = serde_json::from_str(line)?;
            if v["done"].as_bool() == Some(true) {
                Ok(vec![StreamEvent::Completed {
                    finish_reason: FinishReason::Stop,
                    usage: TokenUsage::default(),
                }])
            } else {
                Ok(vec![StreamEvent::TextDelta(
                    v["response"].as_str().unwrap().to_owned(),
                )])
            }
        });

        writer
            .write_all(b"{\"response\":\"abc\",\"done\":false}\n")
            .await
            .unwrap();
        writer.flush().await.unwrap();

        assert_eq!(
            stream.next().await.unwrap().unwrap(),
            StreamEvent::TextDelta("abc".to_owned())
        );

        cancel_trigger.cancel();
        let next = stream.next().await.unwrap();
        assert!(matches!(next, Err(BackendError::Cancelled)));
        assert!(stream.next().await.is_none());
    }
}
