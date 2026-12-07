//! Incremental Server-Sent Events (SSE) parser and cancellation-aware stream driver.

use std::collections::VecDeque;
use std::pin::Pin;

use bytes::Bytes;
use futures_core::Stream;
use futures_util::stream::{self, StreamExt};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio_util::sync::CancellationToken;

use crate::adapter::{BackendError, StreamBox, StreamEvent};

/// Byte-level line splitter that buffers across chunk boundaries so multi-byte UTF-8
/// sequences split across chunks are decoded only after a complete line arrives.
#[derive(Debug, Default)]
pub(crate) struct LineSplitter {
    buf: Vec<u8>,
}

impl LineSplitter {
    /// Appends `bytes` and returns all complete `\n` / `\r\n`-terminated lines.
    pub(crate) fn push_bytes(&mut self, bytes: &[u8]) -> Result<Vec<String>, BackendError> {
        self.buf.extend_from_slice(bytes);
        let mut lines = Vec::new();
        let mut start = 0;

        while let Some(rel_nl) = self.buf[start..].iter().position(|&b| b == b'\n') {
            let nl_idx = start + rel_nl;
            let mut line_bytes = &self.buf[start..nl_idx];
            if line_bytes.last() == Some(&b'\r') {
                line_bytes = &line_bytes[..line_bytes.len() - 1];
            }
            let line = std::str::from_utf8(line_bytes)
                .map_err(|e| BackendError::Stream(format!("invalid UTF-8 in stream line: {e}")))?;
            lines.push(line.to_owned());
            start = nl_idx + 1;
        }

        if start > 0 {
            self.buf.drain(..start);
        }

        Ok(lines)
    }

    /// Flushes any remaining buffered bytes at EOF as a final line.
    pub(crate) fn finish(&mut self) -> Result<Option<String>, BackendError> {
        if self.buf.is_empty() {
            return Ok(None);
        }
        let mut slice = self.buf.as_slice();
        if slice.last() == Some(&b'\r') {
            slice = &slice[..slice.len() - 1];
        }
        let line = std::str::from_utf8(slice)
            .map_err(|e| BackendError::Stream(format!("invalid UTF-8 at stream EOF: {e}")))?
            .to_owned();
        self.buf.clear();
        Ok(Some(line))
    }
}

/// Shared trait enabling [`drive_framed_stream`] to power both SSE and NDJSON decoders.
pub(crate) trait FrameDecoder: Send {
    type Frame: Send;
    fn push_bytes(&mut self, bytes: &[u8]) -> Result<Vec<Self::Frame>, BackendError>;
    fn finish(&mut self) -> Result<Option<Self::Frame>, BackendError>;
}

/// Shared trait mapping decoded frames into [`StreamEvent`] items.
pub(crate) trait FrameHandler<F>: Send {
    fn on_frame(&mut self, frame: F) -> Result<Vec<StreamEvent>, BackendError>;
    fn on_eof(&mut self) -> Result<Vec<StreamEvent>, BackendError> {
        Ok(Vec::new())
    }
}

struct StreamDriverState<D, H> {
    bytes_stream: Pin<Box<dyn Stream<Item = Result<Bytes, BackendError>> + Send>>,
    decoder: D,
    handler: H,
    cancel: CancellationToken,
    pending: VecDeque<Result<StreamEvent, BackendError>>,
    done: bool,
}

/// Converts a raw byte stream into a [`StreamBox`] using `decoder` and `handler`,
/// checking `cancel` before and during every chunk poll.
pub(crate) fn drive_framed_stream<S, E, D, H>(
    bytes_stream: S,
    cancel: CancellationToken,
    decoder: D,
    handler: H,
) -> StreamBox
where
    S: Stream<Item = Result<Bytes, E>> + Send + 'static,
    E: Into<BackendError> + Send + 'static,
    D: FrameDecoder + 'static,
    H: FrameHandler<D::Frame> + 'static,
{
    let mapped_bytes: Pin<Box<dyn Stream<Item = Result<Bytes, BackendError>> + Send>> =
        Box::pin(bytes_stream.map(|res| res.map_err(Into::into)));

    let initial = StreamDriverState {
        bytes_stream: mapped_bytes,
        decoder,
        handler,
        cancel,
        pending: VecDeque::new(),
        done: false,
    };

    Box::pin(stream::unfold(initial, |mut state| async move {
        loop {
            if let Some(item) = state.pending.pop_front() {
                return Some((item, state));
            }
            if state.done {
                return None;
            }
            if state.cancel.is_cancelled() {
                state.done = true;
                return Some((Err(BackendError::Cancelled), state));
            }

            tokio::select! {
                biased;
                _ = state.cancel.cancelled() => {
                    state.done = true;
                    return Some((Err(BackendError::Cancelled), state));
                }
                next_chunk = state.bytes_stream.next() => {
                    match next_chunk {
                        Some(Ok(chunk)) => {
                            if state.cancel.is_cancelled() {
                                state.done = true;
                                return Some((Err(BackendError::Cancelled), state));
                            }
                            match state.decoder.push_bytes(&chunk) {
                                Ok(frames) => {
                                    for frame in frames {
                                        match state.handler.on_frame(frame) {
                                            Ok(events) => {
                                                for ev in events {
                                                    state.pending.push_back(Ok(ev));
                                                }
                                            }
                                            Err(err) => {
                                                state.done = true;
                                                state.pending.push_back(Err(err));
                                                break;
                                            }
                                        }
                                    }
                                }
                                Err(err) => {
                                    state.done = true;
                                    return Some((Err(err), state));
                                }
                            }
                        }
                        Some(Err(err)) => {
                            state.done = true;
                            return Some((Err(err), state));
                        }
                        None => {
                            state.done = true;
                            match state.decoder.finish() {
                                Ok(Some(frame)) => match state.handler.on_frame(frame) {
                                    Ok(events) => {
                                        for ev in events {
                                            state.pending.push_back(Ok(ev));
                                        }
                                    }
                                    Err(err) => {
                                        state.pending.push_back(Err(err));
                                        continue;
                                    }
                                },
                                Ok(None) => {}
                                Err(err) => {
                                    state.pending.push_back(Err(err));
                                    continue;
                                }
                            }
                            match state.handler.on_eof() {
                                Ok(events) => {
                                    for ev in events {
                                        state.pending.push_back(Ok(ev));
                                    }
                                }
                                Err(err) => {
                                    state.pending.push_back(Err(err));
                                }
                            }
                        }
                    }
                }
            }
        }
    }))
}

/// Adapts a `tokio::io::AsyncRead` into a `Stream<Item = Result<Bytes, BackendError>>`.
pub(crate) fn reader_to_byte_stream<R>(
    reader: R,
) -> impl Stream<Item = Result<Bytes, BackendError>> + Send + 'static
where
    R: AsyncRead + Send + Unpin + 'static,
{
    stream::unfold(Some(reader), |maybe_reader| async move {
        let mut reader = maybe_reader?;
        let mut buf = vec![0u8; 8192];
        match reader.read(&mut buf).await {
            Ok(0) => None,
            Ok(n) => {
                buf.truncate(n);
                Some((Ok(Bytes::from(buf)), Some(reader)))
            }
            Err(err) => Some((Err(BackendError::Io(err)), None)),
        }
    })
}

/// A single decoded Server-Sent Events frame (`event` + joined `data` lines).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SseFrame {
    pub event: Option<String>,
    pub data: String,
}

/// Incremental SSE frame decoder supporting split lines and split UTF-8 sequences.
#[derive(Debug, Default)]
pub struct SseDecoder {
    splitter: LineSplitter,
    current_event: Option<String>,
    data_lines: Vec<String>,
    has_data: bool,
}

impl SseDecoder {
    /// Creates a new `SseDecoder`.
    pub fn new() -> Self {
        Self::default()
    }

    fn process_line(&mut self, line: &str) -> Option<SseFrame> {
        if line.is_empty() {
            return self.take_frame();
        }
        if line.starts_with(':') {
            return None;
        }
        let (field, raw_val) = match line.split_once(':') {
            Some((f, v)) => (f, v.strip_prefix(' ').unwrap_or(v)),
            None => (line, ""),
        };
        match field {
            "event" => {
                self.current_event = Some(raw_val.to_owned());
            }
            "data" => {
                self.data_lines.push(raw_val.to_owned());
                self.has_data = true;
            }
            _ => {}
        }
        None
    }

    fn take_frame(&mut self) -> Option<SseFrame> {
        let event = self.current_event.take();
        if !self.has_data {
            return None;
        }
        self.has_data = false;
        let data = self.data_lines.join("\n");
        self.data_lines.clear();
        Some(SseFrame { event, data })
    }

    /// Feeds raw bytes into the decoder and returns all complete SSE frames.
    pub fn push_bytes(&mut self, bytes: &[u8]) -> Result<Vec<SseFrame>, BackendError> {
        let lines = self.splitter.push_bytes(bytes)?;
        let mut frames = Vec::new();
        for line in lines {
            if let Some(frame) = self.process_line(&line) {
                frames.push(frame);
            }
        }
        Ok(frames)
    }

    /// Flushes any trailing frame at EOF.
    pub fn finish(&mut self) -> Result<Option<SseFrame>, BackendError> {
        if let Some(tail) = self.splitter.finish()? {
            if let Some(frame) = self.process_line(&tail) {
                return Ok(Some(frame));
            }
        }
        Ok(self.take_frame())
    }
}

impl FrameDecoder for SseDecoder {
    type Frame = SseFrame;

    fn push_bytes(&mut self, bytes: &[u8]) -> Result<Vec<Self::Frame>, BackendError> {
        SseDecoder::push_bytes(self, bytes)
    }

    fn finish(&mut self) -> Result<Option<Self::Frame>, BackendError> {
        SseDecoder::finish(self)
    }
}

/// Callback interface mapping decoded [`SseFrame`]s into [`StreamEvent`]s.
pub trait SseMapper: Send {
    /// Converts a single SSE frame into zero or more [`StreamEvent`]s.
    fn on_frame(&mut self, frame: SseFrame) -> Result<Vec<StreamEvent>, BackendError>;

    /// Invoked once when the SSE stream reaches EOF; can emit deferred completion events.
    fn on_eof(&mut self) -> Result<Vec<StreamEvent>, BackendError> {
        Ok(Vec::new())
    }
}

impl<F> SseMapper for F
where
    F: FnMut(SseFrame) -> Result<Vec<StreamEvent>, BackendError> + Send,
{
    fn on_frame(&mut self, frame: SseFrame) -> Result<Vec<StreamEvent>, BackendError> {
        self(frame)
    }
}

struct SseHandlerAdapter<M>(M);

impl<M: SseMapper> FrameHandler<SseFrame> for SseHandlerAdapter<M> {
    fn on_frame(&mut self, frame: SseFrame) -> Result<Vec<StreamEvent>, BackendError> {
        self.0.on_frame(frame)
    }

    fn on_eof(&mut self) -> Result<Vec<StreamEvent>, BackendError> {
        self.0.on_eof()
    }
}

/// Parses an arbitrary [`Stream`] of byte chunks as SSE into a [`StreamBox`].
pub fn sse_stream<S, E, M>(bytes_stream: S, cancel: CancellationToken, mapper: M) -> StreamBox
where
    S: Stream<Item = Result<Bytes, E>> + Send + 'static,
    E: Into<BackendError> + Send + 'static,
    M: SseMapper + 'static,
{
    drive_framed_stream(
        bytes_stream,
        cancel,
        SseDecoder::new(),
        SseHandlerAdapter(mapper),
    )
}

/// Parses an [`AsyncRead`] byte source as SSE into a [`StreamBox`].
pub fn sse_stream_from_reader<R, M>(reader: R, cancel: CancellationToken, mapper: M) -> StreamBox
where
    R: AsyncRead + Send + Unpin + 'static,
    M: SseMapper + 'static,
{
    sse_stream(reader_to_byte_stream(reader), cancel, mapper)
}

/// Parses a `reqwest::Response` body as SSE into a [`StreamBox`].
pub fn sse_stream_from_response<M>(
    resp: reqwest::Response,
    cancel: CancellationToken,
    mapper: M,
) -> StreamBox
where
    M: SseMapper + 'static,
{
    sse_stream(resp.bytes_stream(), cancel, mapper)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;
    use tabd_core::{FinishReason, TokenUsage};
    use tokio::io::AsyncWriteExt;

    #[test]
    fn sse_decoder_handles_split_utf8_and_split_lines() {
        let mut decoder = SseDecoder::new();
        // Multi-byte UTF-8: "🦀" = [0xF0, 0x9F, 0xA6, 0x80], "中" = [0xE4, 0xB8, 0xAD]
        let raw = b": keepalive comment\nevent: content_block_delta\ndata: {\"text\":\"hi \xF0\x9F\xA6\x80 \xE4\xB8\xAD\"}\n\ndata: line1\ndata: line2\r\n\r\n";

        // Feed byte-by-byte / tiny slices that split right inside the 4-byte emoji!
        let split_at = raw.iter().position(|&b| b == 0xF0).unwrap() + 2;
        let part1 = &raw[..split_at];
        let part2 = &raw[split_at..split_at + 5];
        let part3 = &raw[split_at + 5..];

        let mut frames = Vec::new();
        frames.extend(decoder.push_bytes(part1).unwrap());
        frames.extend(decoder.push_bytes(part2).unwrap());
        frames.extend(decoder.push_bytes(part3).unwrap());
        if let Some(tail) = decoder.finish().unwrap() {
            frames.push(tail);
        }

        assert_eq!(frames.len(), 2);
        assert_eq!(frames[0].event.as_deref(), Some("content_block_delta"));
        let v: Value = serde_json::from_str(&frames[0].data).unwrap();
        assert_eq!(v["text"], "hi 🦀 中");

        assert_eq!(frames[1].event, None);
        assert_eq!(frames[1].data, "line1\nline2");
    }

    #[tokio::test]
    async fn sse_stream_incremental_and_eof_flush() {
        let chunks: Vec<Result<Bytes, std::io::Error>> = vec![
            Ok(Bytes::from_static(b"data: {\"delta\":\"hel")),
            Ok(Bytes::from_static(b"lo \xF0\x9F")),
            Ok(Bytes::from_static(b"\xA6\x80\"}\n\ndata: [DONE]\n")),
        ];
        let byte_stream = futures_util::stream::iter(chunks).map(|r| r.map_err(BackendError::Io));
        let cancel = CancellationToken::new();

        let mut stream = sse_stream(byte_stream, cancel, |frame: SseFrame| {
            if frame.data == "[DONE]" {
                Ok(vec![StreamEvent::Completed {
                    finish_reason: FinishReason::Stop,
                    usage: TokenUsage::default(),
                }])
            } else {
                let v: Value = serde_json::from_str(&frame.data)?;
                Ok(vec![StreamEvent::TextDelta(
                    v["delta"].as_str().unwrap().to_owned(),
                )])
            }
        });

        let mut events = Vec::new();
        while let Some(item) = stream.next().await {
            events.push(item.unwrap());
        }
        assert_eq!(
            events,
            vec![
                StreamEvent::TextDelta("hello 🦀".to_owned()),
                StreamEvent::Completed {
                    finish_reason: FinishReason::Stop,
                    usage: TokenUsage::default(),
                }
            ]
        );
    }

    #[tokio::test]
    async fn sse_stream_respects_cancellation_mid_stream() {
        let (mut writer, reader) = tokio::io::duplex(256);
        let cancel = CancellationToken::new();
        let cancel_clone = cancel.clone();

        let mut stream = sse_stream_from_reader(reader, cancel, |frame: SseFrame| {
            Ok(vec![StreamEvent::TextDelta(frame.data)])
        });

        writer
            .write_all(b"data: chunk1\n\n")
            .await
            .unwrap();
        writer.flush().await.unwrap();

        let first = stream.next().await.unwrap().unwrap();
        assert_eq!(first, StreamEvent::TextDelta("chunk1".to_owned()));

        // Cancel while reader is blocked waiting for more bytes (writer still open).
        cancel_clone.cancel();
        let second = stream.next().await.unwrap();
        assert!(matches!(second, Err(BackendError::Cancelled)));
        assert!(stream.next().await.is_none());
    }
}
