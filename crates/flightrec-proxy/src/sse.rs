//! Server-Sent Events detection, live capture, and timed replay.

use std::convert::Infallible;
use std::future::Future;
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::http::{header, HeaderMap, HeaderName, HeaderValue, StatusCode};
use axum::response::Response;
use bytes::{Bytes, BytesMut};
use flightrec_core::cassette::SseChunk;
use futures_util::StreamExt;

const SSE_MEDIA_TYPE: &str = "text/event-stream";

/// Timing policy used when replaying recorded SSE chunks.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ReplayTimingMode {
    /// Emit every chunk immediately. Intended for CI and other fast replay.
    Instant,
    /// Preserve the recorded `offset_ms` delays between chunks.
    Original,
    /// Scale recorded delays. `2.0` is twice as fast; `0.5` is half speed.
    Scaled(f64),
}

/// Captured SSE payload after the upstream stream completes.
#[derive(Debug, Clone)]
pub(crate) struct CapturedSse {
    /// Reassembled response bytes as received from upstream.
    pub raw: Bytes,
    /// Parsed SSE events with arrival offsets from request start.
    pub chunks: Vec<SseChunk>,
}

/// Return true when `content_type` identifies an SSE response.
pub fn is_sse_content_type(content_type: &str) -> bool {
    content_type.to_ascii_lowercase().contains(SSE_MEDIA_TYPE)
}

/// Return true when reqwest response headers advertise `text/event-stream`.
pub(crate) fn reqwest_headers_indicate_sse(headers: &reqwest::header::HeaderMap) -> bool {
    headers
        .iter()
        .find(|(name, _)| name.as_str().eq_ignore_ascii_case("content-type"))
        .and_then(|(_, value)| value.to_str().ok())
        .is_some_and(is_sse_content_type)
}

/// Incremental SSE decoder that records each completed event with an arrival offset.
#[derive(Debug)]
pub(crate) struct SseDecoder {
    pending: Vec<u8>,
    event: Option<String>,
    data_lines: Vec<String>,
    id: Option<String>,
    chunks: Vec<SseChunk>,
    started: Instant,
}

impl SseDecoder {
    /// Create a decoder whose offsets are measured from `started`.
    pub(crate) fn new(started: Instant) -> Self {
        Self {
            pending: Vec::new(),
            event: None,
            data_lines: Vec::new(),
            id: None,
            chunks: Vec::new(),
            started,
        }
    }

    /// Feed the next upstream bytes into the decoder.
    pub(crate) fn push(&mut self, bytes: &[u8]) {
        self.pending.extend_from_slice(bytes);
        self.consume_complete_lines();
    }

    /// Finish decoding, flushing a trailing event when the stream omitted a blank line.
    pub(crate) fn finish(mut self) -> Vec<SseChunk> {
        if !self.pending.is_empty() {
            let leftover = std::mem::take(&mut self.pending);
            self.handle_line(&leftover);
        }
        self.flush_event();
        self.chunks
    }

    fn consume_complete_lines(&mut self) {
        while let Some((line, rest)) = split_sse_line(&self.pending) {
            let line = line.to_vec();
            self.pending = rest.to_vec();
            self.handle_line(&line);
        }
    }

    fn handle_line(&mut self, line: &[u8]) {
        if line.is_empty() {
            self.flush_event();
            return;
        }
        if line.first() == Some(&b':') {
            return;
        }
        let Ok(text) = std::str::from_utf8(line) else {
            return;
        };
        if let Some(rest) = text.strip_prefix("event:") {
            self.event = Some(rest.trim_start().to_string());
        } else if let Some(rest) = text.strip_prefix("data:") {
            self.data_lines
                .push(rest.strip_prefix(' ').unwrap_or(rest).to_string());
        } else if let Some(rest) = text.strip_prefix("id:") {
            self.id = Some(rest.trim_start().to_string());
        }
    }

    fn flush_event(&mut self) {
        if self.event.is_none() && self.data_lines.is_empty() && self.id.is_none() {
            return;
        }
        self.chunks.push(SseChunk {
            offset_ms: self.started.elapsed().as_millis() as u64,
            event: self.event.take(),
            data: self.data_lines.join("\n"),
            id: self.id.take(),
        });
        self.data_lines.clear();
    }
}

/// Encode one recorded SSE event back to the `text/event-stream` wire format.
pub fn encode_sse_chunk(chunk: &SseChunk) -> Bytes {
    let mut encoded = String::new();
    if let Some(event) = &chunk.event {
        encoded.push_str("event: ");
        encoded.push_str(event);
        encoded.push('\n');
    }
    if let Some(id) = &chunk.id {
        encoded.push_str("id: ");
        encoded.push_str(id);
        encoded.push('\n');
    }
    if chunk.data.is_empty() {
        encoded.push_str("data:\n");
    } else {
        for line in chunk.data.split('\n') {
            encoded.push_str("data: ");
            encoded.push_str(line);
            encoded.push('\n');
        }
    }
    encoded.push('\n');
    Bytes::from(encoded)
}

/// Delay applied before emitting a chunk at `offset_ms`.
pub fn replay_delay(
    timing: ReplayTimingMode,
    previous_offset_ms: u64,
    offset_ms: u64,
    first_chunk: bool,
) -> Duration {
    let delta_ms = if first_chunk {
        offset_ms
    } else {
        offset_ms.saturating_sub(previous_offset_ms)
    };
    match timing {
        ReplayTimingMode::Instant => Duration::ZERO,
        ReplayTimingMode::Original => Duration::from_millis(delta_ms),
        ReplayTimingMode::Scaled(factor) if factor > 0.0 && factor.is_finite() => {
            Duration::from_secs_f64((delta_ms as f64) / 1000.0 / factor)
        }
        ReplayTimingMode::Scaled(_) => Duration::ZERO,
    }
}

/// Build a streaming `text/event-stream` response from recorded SSE chunks.
pub fn sse_response_stream(chunks: Vec<SseChunk>, timing: ReplayTimingMode) -> Response {
    sse_response_stream_with_status(StatusCode::OK, HeaderMap::new(), chunks, timing)
}

/// Build a streaming SSE response, copying `headers` and forcing `text/event-stream`.
pub fn sse_response_stream_with_status(
    status: StatusCode,
    headers: HeaderMap,
    chunks: Vec<SseChunk>,
    timing: ReplayTimingMode,
) -> Response {
    let stream = futures_util::stream::unfold(
        ReplayCursor {
            chunks,
            index: 0,
            previous_offset_ms: 0,
            timing,
        },
        |mut cursor| async move {
            if cursor.index >= cursor.chunks.len() {
                return None;
            }
            let chunk = cursor.chunks[cursor.index].clone();
            let delay = replay_delay(
                cursor.timing,
                cursor.previous_offset_ms,
                chunk.offset_ms,
                cursor.index == 0,
            );
            if !delay.is_zero() {
                tokio::time::sleep(delay).await;
            }
            cursor.previous_offset_ms = chunk.offset_ms;
            cursor.index += 1;
            Some((Ok::<Bytes, Infallible>(encode_sse_chunk(&chunk)), cursor))
        },
    );

    let mut builder = Response::builder().status(status);
    if let Some(header_map) = builder.headers_mut() {
        for (name, value) in headers.iter() {
            if name == header::CONTENT_TYPE || name == header::CONTENT_LENGTH {
                continue;
            }
            header_map.append(name, value.clone());
        }
        header_map.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("text/event-stream"),
        );
        header_map.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    }

    builder.body(Body::from_stream(stream)).unwrap_or_else(|_| {
        Response::builder()
            .status(StatusCode::INTERNAL_SERVER_ERROR)
            .body(Body::from("failed to build SSE replay response"))
            .unwrap_or_else(|_| Response::new(Body::empty()))
    })
}

struct ReplayCursor {
    chunks: Vec<SseChunk>,
    index: usize,
    previous_offset_ms: u64,
    timing: ReplayTimingMode,
}

/// Stream an upstream SSE response to the client while capturing chunks.
///
/// Upstream bytes are forwarded as they arrive. After the stream ends,
/// `on_complete` runs with the reassembled payload and parsed [`SseChunk`]
/// values, and only then is the client body closed.
pub(crate) fn passthrough_sse_response<F, Fut>(
    status: u16,
    headers: &reqwest::header::HeaderMap,
    upstream: reqwest::Response,
    started: Instant,
    hop_by_hop: impl Fn(&str) -> bool + Send + Sync + 'static,
    on_complete: F,
) -> Response
where
    F: FnOnce(CapturedSse) -> Fut + Send + 'static,
    Fut: Future<Output = ()> + Send + 'static,
{
    let (chunk_tx, chunk_rx) = tokio::sync::mpsc::channel::<Result<Bytes, std::io::Error>>(32);

    tokio::spawn(async move {
        let mut decoder = SseDecoder::new(started);
        let mut raw = BytesMut::new();
        let mut stream = upstream.bytes_stream();

        while let Some(item) = stream.next().await {
            match item {
                Ok(bytes) => {
                    decoder.push(&bytes);
                    raw.extend_from_slice(&bytes);
                    if chunk_tx.send(Ok(bytes)).await.is_err() {
                        // Client disconnected; keep draining upstream so the
                        // cassette still records the remainder of the stream.
                    }
                }
                Err(err) => {
                    let _ = chunk_tx
                        .send(Err(std::io::Error::other(err.to_string())))
                        .await;
                    break;
                }
            }
        }

        on_complete(CapturedSse {
            raw: raw.freeze(),
            chunks: decoder.finish(),
        })
        .await;
    });

    let body_stream = futures_util::stream::unfold(chunk_rx, |mut chunk_rx| async move {
        chunk_rx.recv().await.map(|item| (item, chunk_rx))
    });

    build_streaming_response(status, headers, Body::from_stream(body_stream), hop_by_hop)
}

fn build_streaming_response(
    status: u16,
    headers: &reqwest::header::HeaderMap,
    body: Body,
    hop_by_hop: impl Fn(&str) -> bool,
) -> Response {
    let mut builder = Response::builder().status(status);
    if let Some(header_map) = builder.headers_mut() {
        for (name, value) in headers {
            if hop_by_hop(name.as_str()) {
                continue;
            }
            if let (Ok(header_name), Ok(header_value)) = (
                HeaderName::from_bytes(name.as_str().as_bytes()),
                HeaderValue::from_bytes(value.as_bytes()),
            ) {
                header_map.append(header_name, header_value);
            }
        }
    }
    builder.body(body).unwrap_or_else(|_| {
        Response::builder()
            .status(StatusCode::BAD_GATEWAY)
            .body(Body::from("failed to build SSE response"))
            .unwrap_or_else(|_| Response::new(Body::empty()))
    })
}

fn split_sse_line(buffer: &[u8]) -> Option<(&[u8], &[u8])> {
    let mut index = 0;
    while index < buffer.len() {
        match buffer[index] {
            b'\n' => {
                let mut line_end = index;
                if line_end > 0 && buffer[line_end - 1] == b'\r' {
                    line_end -= 1;
                }
                return Some((&buffer[..line_end], &buffer[index + 1..]));
            }
            b'\r' => {
                if index + 1 < buffer.len() && buffer[index + 1] == b'\n' {
                    return Some((&buffer[..index], &buffer[index + 2..]));
                }
                if index + 1 == buffer.len() {
                    // Might be the first byte of CRLF; wait for more input.
                    return None;
                }
                return Some((&buffer[..index], &buffer[index + 1..]));
            }
            _ => index += 1,
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_sse_content_types() {
        assert!(is_sse_content_type("text/event-stream"));
        assert!(is_sse_content_type("text/event-stream; charset=utf-8"));
        assert!(is_sse_content_type("Text/Event-Stream"));
        assert!(!is_sse_content_type("application/json"));
    }

    #[test]
    fn decoder_splits_events_across_http_chunks() {
        let started = Instant::now();
        let mut decoder = SseDecoder::new(started);
        decoder.push(b"data: {\"delta\":\"Hel");
        decoder.push(b"lo\"}\n\ndata: [DONE]\n\n");
        let chunks = decoder.finish();
        assert_eq!(chunks.len(), 2);
        assert_eq!(chunks[0].data, "{\"delta\":\"Hello\"}");
        assert_eq!(chunks[1].data, "[DONE]");
    }

    fn parse_sse_chunks(bytes: &[u8], started: Instant) -> Vec<SseChunk> {
        let mut decoder = SseDecoder::new(started);
        decoder.push(bytes);
        decoder.finish()
    }

    #[test]
    fn decoder_records_event_name_and_id() {
        let chunks = parse_sse_chunks(
            b"event: message_start\nid: 7\ndata: {\"ok\":true}\n\n",
            Instant::now(),
        );
        assert_eq!(chunks.len(), 1);
        assert_eq!(chunks[0].event.as_deref(), Some("message_start"));
        assert_eq!(chunks[0].id.as_deref(), Some("7"));
        assert_eq!(chunks[0].data, "{\"ok\":true}");
    }

    #[test]
    fn encode_round_trip_preserves_multiline_data() {
        let chunk = SseChunk {
            offset_ms: 4,
            event: Some("delta".into()),
            data: "line-one\nline-two".into(),
            id: Some("abc".into()),
        };
        let encoded = encode_sse_chunk(&chunk);
        let parsed = parse_sse_chunks(&encoded, Instant::now());
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].event, chunk.event);
        assert_eq!(parsed[0].id, chunk.id);
        assert_eq!(parsed[0].data, chunk.data);
    }

    #[test]
    fn replay_delay_honors_timing_modes() {
        assert_eq!(
            replay_delay(ReplayTimingMode::Instant, 0, 80, true),
            Duration::ZERO
        );
        assert_eq!(
            replay_delay(ReplayTimingMode::Original, 20, 80, false),
            Duration::from_millis(60)
        );
        assert_eq!(
            replay_delay(ReplayTimingMode::Scaled(2.0), 0, 80, true),
            Duration::from_millis(40)
        );
        assert_eq!(
            replay_delay(ReplayTimingMode::Scaled(0.5), 0, 80, true),
            Duration::from_millis(160)
        );
    }
}
