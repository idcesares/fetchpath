//! Response body streaming, redirect draining, and incremental decompression
//! for hyper (H1/H2) and h3 (QUIC) responses.

use super::super::BackendError;
use super::pool::{DECOMPRESS_CHUNK_BYTES, MAX_REDIRECT_DRAIN_BYTES};
use super::{LaneEvent, is_redirect_status};
use async_compression::tokio::bufread::{BrotliDecoder, GzipDecoder, ZlibDecoder};
use bytes::{Buf, Bytes};
use http::HeaderMap;
use http_body_util::BodyExt;
use std::io;
use std::sync::{Arc, mpsc};
use tokio::io::{AsyncRead, AsyncReadExt, BufReader};
use tokio::sync::Semaphore;
use tokio::task::JoinHandle;

pub(super) async fn finish_hyper_body(
    id: usize,
    status: u32,
    headers: &HeaderMap,
    allow_compression: bool,
    mut body: hyper::body::Incoming,
    sem: &Arc<Semaphore>,
    tx: &mpsc::Sender<LaneEvent>,
) -> Result<bool, BackendError> {
    if is_redirect_status(status) {
        let mut drained = 0usize;
        while let Some(frame) = body.frame().await {
            let frame = frame.map_err(|e| BackendError::Transport(e.to_string()))?;
            if let Ok(data) = frame.into_data() {
                drained = drained.saturating_add(data.len());
                if drained > MAX_REDIRECT_DRAIN_BYTES {
                    return Ok(false);
                }
            }
        }
        return Ok(true);
    }

    let encoding = content_encoding(headers);
    if allow_compression && let Some(enc) = encoding {
        stream_decompressed_hyper(id, enc, body, sem, tx).await?;
        return Ok(true);
    }

    loop {
        // Acquire a channel permit before polling the next body frame so
        // backpressure stops calling `Incoming::poll_frame` (which releases
        // `h2` stream flow-control capacity immediately on yield).
        let permit = Arc::clone(sem)
            .acquire_owned()
            .await
            .map_err(|_| BackendError::WriteAborted)?;
        let Some(frame) = body.frame().await else {
            break;
        };
        let frame = frame.map_err(|e| BackendError::Transport(e.to_string()))?;
        if let Ok(data) = frame.into_data()
            && !data.is_empty()
            && tx
                .send(LaneEvent::Data {
                    id,
                    chunk: data,
                    _permit: permit,
                })
                .is_err()
        {
            return Err(BackendError::WriteAborted);
        }
    }
    Ok(true)
}

/// Aborts a spawned helper task if the enclosing future is cancelled/dropped,
/// preventing detached readers from retaining network streams indefinitely.
struct AbortOnDrop<T>(Option<JoinHandle<T>>);

impl<T> AbortOnDrop<T> {
    fn new(handle: JoinHandle<T>) -> Self {
        Self(Some(handle))
    }

    async fn join(mut self) -> Result<T, tokio::task::JoinError> {
        let result = self.0.as_mut().expect("AbortOnDrop joined only once").await;
        self.0 = None;
        result
    }
}

impl<T> Drop for AbortOnDrop<T> {
    fn drop(&mut self) {
        if let Some(handle) = self.0.take() {
            handle.abort();
        }
    }
}

pub(super) async fn finish_h3_body(
    id: usize,
    status: u32,
    headers: &HeaderMap,
    allow_compression: bool,
    mut stream: h3::client::RequestStream<h3_quinn::BidiStream<Bytes>, Bytes>,
    sem: &Arc<Semaphore>,
    tx: &mpsc::Sender<LaneEvent>,
) -> Result<(), BackendError> {
    if is_redirect_status(status) {
        return Ok(());
    }
    let encoding = content_encoding(headers);
    let expected_wire_len = headers
        .get("content-length")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok());

    if allow_compression && let Some(enc) = encoding {
        let (chunk_tx, chunk_rx) = tokio::sync::mpsc::channel::<io::Result<Bytes>>(8);
        let reader_task = AbortOnDrop::new(tokio::spawn(async move {
            let mut wire_bytes: u64 = 0;
            loop {
                match stream.recv_data().await {
                    Ok(Some(mut buf)) => {
                        let bytes = buf.copy_to_bytes(buf.remaining());
                        wire_bytes += bytes.len() as u64;
                        if !bytes.is_empty() {
                            // Keep draining transport frames even if the decoder
                            // already reached stream end, so trailing transport
                            // errors and encoded Content-Length are always checked.
                            let _ = chunk_tx.send(Ok(bytes)).await;
                        }
                    }
                    Ok(None) => return Ok(wire_bytes),
                    Err(e) => {
                        let detail = format!("HTTP/3 stream error: {e}");
                        let _ = chunk_tx.send(Err(io::Error::other(detail.clone()))).await;
                        return Err(BackendError::Transport(detail));
                    }
                }
            }
        }));
        let decode_res = decode_and_emit(id, enc, ChannelReader::new(chunk_rx), sem, tx).await;
        decode_res?;
        let wire_bytes = reader_task
            .join()
            .await
            .map_err(|_| BackendError::Transport("HTTP/3 body reader task aborted".into()))??;
        if let Some(expected) = expected_wire_len
            && wire_bytes != expected
        {
            return Err(BackendError::Transport(format!(
                "HTTP/3 response declared {expected} encoded bytes but delivered {wire_bytes}"
            )));
        }
        return Ok(());
    }

    let mut received: u64 = 0;
    while let Some(mut buf) = stream
        .recv_data()
        .await
        .map_err(|e| BackendError::Transport(format!("HTTP/3 stream read failed: {e}")))?
    {
        let data = buf.copy_to_bytes(buf.remaining());
        if data.is_empty() {
            continue;
        }
        received += data.len() as u64;
        let permit = Arc::clone(sem)
            .acquire_owned()
            .await
            .map_err(|_| BackendError::WriteAborted)?;
        if tx
            .send(LaneEvent::Data {
                id,
                chunk: data,
                _permit: permit,
            })
            .is_err()
        {
            return Err(BackendError::WriteAborted);
        }
    }
    if let Some(expected) = expected_wire_len
        && received != expected
    {
        return Err(BackendError::Transport(format!(
            "HTTP/3 response declared {expected} bytes but delivered {received}"
        )));
    }
    Ok(())
}

#[derive(Clone, Copy)]
enum ContentEncoding {
    Gzip,
    Deflate,
    Brotli,
}

fn content_encoding(headers: &HeaderMap) -> Option<ContentEncoding> {
    let raw = headers.get("content-encoding")?.to_str().ok()?.trim();
    if raw.eq_ignore_ascii_case("gzip") || raw.eq_ignore_ascii_case("x-gzip") {
        Some(ContentEncoding::Gzip)
    } else if raw.eq_ignore_ascii_case("deflate") {
        Some(ContentEncoding::Deflate)
    } else if raw.eq_ignore_ascii_case("br") {
        Some(ContentEncoding::Brotli)
    } else {
        None
    }
}

struct ChannelReader {
    rx: tokio::sync::mpsc::Receiver<io::Result<Bytes>>,
    current: Bytes,
}

impl ChannelReader {
    fn new(rx: tokio::sync::mpsc::Receiver<io::Result<Bytes>>) -> Self {
        Self {
            rx,
            current: Bytes::new(),
        }
    }
}

impl AsyncRead for ChannelReader {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<io::Result<()>> {
        if !self.current.is_empty() {
            let take = self.current.len().min(buf.remaining());
            buf.put_slice(&self.current.split_to(take));
            return std::task::Poll::Ready(Ok(()));
        }
        match self.rx.poll_recv(cx) {
            std::task::Poll::Pending => std::task::Poll::Pending,
            std::task::Poll::Ready(None) => std::task::Poll::Ready(Ok(())),
            std::task::Poll::Ready(Some(Err(err))) => std::task::Poll::Ready(Err(err)),
            std::task::Poll::Ready(Some(Ok(mut chunk))) => {
                let take = chunk.len().min(buf.remaining());
                buf.put_slice(&chunk.split_to(take));
                self.current = chunk;
                std::task::Poll::Ready(Ok(()))
            }
        }
    }
}

async fn stream_decompressed_hyper(
    id: usize,
    encoding: ContentEncoding,
    mut body: hyper::body::Incoming,
    sem: &Arc<Semaphore>,
    tx: &mpsc::Sender<LaneEvent>,
) -> Result<(), BackendError> {
    let (chunk_tx, chunk_rx) = tokio::sync::mpsc::channel::<io::Result<Bytes>>(8);
    let feeder = AbortOnDrop::new(tokio::spawn(async move {
        while let Some(frame) = body.frame().await {
            match frame {
                Ok(frame) => {
                    if let Ok(data) = frame.into_data()
                        && !data.is_empty()
                    {
                        let _ = chunk_tx.send(Ok(data)).await;
                    }
                }
                Err(e) => {
                    let msg = e.to_string();
                    let _ = chunk_tx.send(Err(io::Error::other(msg.clone()))).await;
                    return Err(BackendError::Transport(msg));
                }
            }
        }
        Ok(())
    }));
    decode_and_emit(id, encoding, ChannelReader::new(chunk_rx), sem, tx).await?;
    // Wait for the transport body to reach clean EOF so a trailing framing or
    // Content-Length error after a complete compressed stream cannot succeed.
    feeder
        .join()
        .await
        .map_err(|_| BackendError::Transport("HTTP body reader task aborted".into()))?
}

async fn decode_and_emit<R: AsyncRead + Unpin>(
    id: usize,
    encoding: ContentEncoding,
    reader: R,
    sem: &Arc<Semaphore>,
    tx: &mpsc::Sender<LaneEvent>,
) -> Result<(), BackendError> {
    let buf_reader = BufReader::new(reader);
    match encoding {
        ContentEncoding::Gzip => {
            let mut dec = GzipDecoder::new(buf_reader);
            dec.multiple_members(true);
            pump_async_read(id, &mut dec, sem, tx).await
        }
        ContentEncoding::Deflate => {
            let mut dec = ZlibDecoder::new(buf_reader);
            pump_async_read(id, &mut dec, sem, tx).await
        }
        ContentEncoding::Brotli => {
            let mut dec = BrotliDecoder::new(buf_reader);
            pump_async_read(id, &mut dec, sem, tx).await
        }
    }
}

async fn pump_async_read<R: AsyncRead + Unpin>(
    id: usize,
    reader: &mut R,
    sem: &Arc<Semaphore>,
    tx: &mpsc::Sender<LaneEvent>,
) -> Result<(), BackendError> {
    let mut buf = vec![0_u8; DECOMPRESS_CHUNK_BYTES];
    loop {
        let n = reader
            .read(&mut buf)
            .await
            .map_err(|e| BackendError::Transport(format!("decompression error: {e}")))?;
        if n == 0 {
            return Ok(());
        }
        let permit = Arc::clone(sem)
            .acquire_owned()
            .await
            .map_err(|_| BackendError::WriteAborted)?;
        if tx
            .send(LaneEvent::Data {
                id,
                chunk: Bytes::copy_from_slice(&buf[..n]),
                _permit: permit,
            })
            .is_err()
        {
            return Err(BackendError::WriteAborted);
        }
    }
}
