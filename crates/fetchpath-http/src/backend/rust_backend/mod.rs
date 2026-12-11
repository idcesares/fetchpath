//! Pure-Rust async HTTP/1.1, HTTP/2, and HTTP/3 (QUIC) transport backend
//! built on `tokio`, `hyper`, `h2`, `quinn`/`h3`, and `rustls` with the OS
//! platform certificate verifier (FP-152).

mod body;
mod connect;
mod pool;
mod proxy;

pub(crate) use pool::RustPartitionPool;

use super::cookies::{cookie_header_for_url, merge_set_cookies};
use super::{
    BackendError, BackendLaneHandler, BackendRequest, DetachedLane, HttpBackendSession,
    LaneCompletion,
};
use crate::{ConnectionPartition, Protocol, TransferError};
use body::{finish_h3_body, finish_hyper_body};
use bytes::Bytes;
use connect::acquire_connection;
use http::{HeaderMap, HeaderName, HeaderValue, Method, Request, Uri, Version};
use http_body_util::Empty;
use pool::{
    H2Lease, H3_AVAILABLE_TTL, H3Hint, OriginKey, PooledH2, PooledH3, SessionPool, runtime,
};
use proxy::base64_encode;
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::Ordering;
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, oneshot};
use tokio::task::JoinHandle;
use url::Url;

enum LaneEvent {
    Headers {
        id: usize,
        lines: Vec<Vec<u8>>,
        status: u32,
        connections_opened: u32,
        fallback_reason: Option<&'static str>,
    },
    Data {
        id: usize,
        chunk: Bytes,
        _permit: OwnedSemaphorePermit,
    },
    Done {
        id: usize,
        result: Result<(), BackendError>,
        connections_opened: u32,
        status: Option<u32>,
        response_cookies: Vec<String>,
        fallback_reason: Option<&'static str>,
    },
}

struct LaneEntry<H> {
    handler: H,
    cancel_tx: Option<oneshot::Sender<()>>,
    task: JoinHandle<()>,
    pub(super) connections_opened: u32,
    status_code: Option<u32>,
    response_cookies: Vec<String>,
    pub(super) fallback_reason: Option<&'static str>,
    aborted: bool,
    completed: bool,
}

pub(crate) struct RustSession<H: BackendLaneHandler> {
    lanes: HashMap<usize, LaneEntry<H>>,
    pool: Arc<SessionPool>,
    event_tx: mpsc::Sender<LaneEvent>,
    event_rx: mpsc::Receiver<LaneEvent>,
    pending: VecDeque<LaneEvent>,
}

impl<H: BackendLaneHandler> Drop for RustSession<H> {
    fn drop(&mut self) {
        for (_, mut entry) in self.lanes.drain() {
            if let Some(tx) = entry.cancel_tx.take() {
                let _ = tx.send(());
            }
            entry.task.abort();
        }
        self.pool.flush_to_partition();
    }
}

impl<H: BackendLaneHandler> RustSession<H> {
    pub(crate) fn open(pool: Option<Arc<ConnectionPartition>>) -> Result<Self, TransferError> {
        let _ = runtime()?;
        let (event_tx, event_rx) = mpsc::channel();
        Ok(Self {
            lanes: HashMap::new(),
            pool: Arc::new(SessionPool::new(pool)),
            event_tx,
            event_rx,
            pending: VecDeque::new(),
        })
    }

    fn cancel_lane(entry: &mut LaneEntry<H>) {
        entry.aborted = true;
        if let Some(tx) = entry.cancel_tx.take() {
            let _ = tx.send(());
        }
        entry.task.abort();
    }
}

fn lane_channel_permits(receive_buffer_bytes: usize) -> usize {
    (receive_buffer_bytes / 16_384).clamp(8, 64)
}

impl<H: BackendLaneHandler> HttpBackendSession<H> for RustSession<H> {
    fn add_lane(
        &mut self,
        id: usize,
        request: BackendRequest,
        handler: H,
    ) -> Result<(), TransferError> {
        let rt = runtime()?;
        let (cancel_tx, cancel_rx) = oneshot::channel();
        let tx = self.event_tx.clone();
        let pool = Arc::clone(&self.pool);
        let permits = lane_channel_permits(request.receive_buffer_bytes);
        let sem = Arc::new(Semaphore::new(permits));
        let task = rt.spawn(async move {
            run_lane(id, request, pool, sem, tx, cancel_rx).await;
        });
        self.lanes.insert(
            id,
            LaneEntry {
                handler,
                cancel_tx: Some(cancel_tx),
                task,
                connections_opened: 0,
                status_code: None,
                response_cookies: Vec::new(),
                fallback_reason: None,
                aborted: false,
                completed: false,
            },
        );
        Ok(())
    }

    fn get_lane(&self, id: usize) -> Option<&H> {
        self.lanes.get(&id).map(|entry| &entry.handler)
    }

    fn remove_lane(&mut self, id: usize) -> Result<DetachedLane<H>, TransferError> {
        let mut entry = self
            .lanes
            .remove(&id)
            .ok_or_else(|| TransferError::Transport("unknown lane handle".into()))?;
        Self::cancel_lane(&mut entry);
        Ok(DetachedLane {
            handler: entry.handler,
            connections_opened: entry.connections_opened,
            status_code: entry.status_code,
            response_cookies: entry.response_cookies,
            fallback_reason: entry.fallback_reason,
        })
    }

    fn perform(&mut self) -> Result<Vec<LaneCompletion>, TransferError> {
        while let Ok(event) = self.event_rx.try_recv() {
            self.pending.push_back(event);
        }

        let mut completions = Vec::new();

        // Poll cancellation progress hooks across active lanes.
        let active_ids: Vec<usize> = self
            .lanes
            .iter()
            .filter(|(_, e)| !e.aborted && !e.completed)
            .map(|(&id, _)| id)
            .collect();
        for id in active_ids {
            if let Some(entry) = self.lanes.get_mut(&id)
                && !entry.handler.on_progress()
            {
                Self::cancel_lane(entry);
                entry.completed = true;
                completions.push(LaneCompletion {
                    id,
                    result: Err(BackendError::Transport("transfer cancelled".into())),
                });
            }
        }

        while let Some(event) = self.pending.pop_front() {
            match event {
                LaneEvent::Headers {
                    id,
                    lines,
                    status,
                    connections_opened,
                    fallback_reason,
                } => {
                    let Some(entry) = self.lanes.get_mut(&id) else {
                        continue;
                    };
                    if entry.aborted || entry.completed {
                        continue;
                    }
                    entry.connections_opened = entry.connections_opened.max(connections_opened);
                    entry.status_code = Some(status);
                    if fallback_reason.is_some() {
                        entry.fallback_reason = fallback_reason;
                    }
                    for line in lines {
                        if !entry.handler.on_header(&line) {
                            Self::cancel_lane(entry);
                            entry.completed = true;
                            completions.push(LaneCompletion {
                                id,
                                result: Err(BackendError::WriteAborted),
                            });
                            break;
                        }
                    }
                }
                LaneEvent::Data { id, chunk, _permit } => {
                    let Some(entry) = self.lanes.get_mut(&id) else {
                        continue;
                    };
                    if entry.aborted || entry.completed {
                        continue;
                    }
                    if chunk.is_empty() {
                        continue;
                    }
                    let written = entry.handler.on_write(&chunk);
                    if written < chunk.len() {
                        Self::cancel_lane(entry);
                        entry.completed = true;
                        completions.push(LaneCompletion {
                            id,
                            result: Err(BackendError::WriteAborted),
                        });
                    }
                }
                LaneEvent::Done {
                    id,
                    result,
                    connections_opened,
                    status,
                    response_cookies,
                    fallback_reason,
                } => {
                    let Some(entry) = self.lanes.get_mut(&id) else {
                        continue;
                    };
                    if entry.aborted || entry.completed {
                        continue;
                    }
                    entry.connections_opened = entry.connections_opened.max(connections_opened);
                    if status.is_some() {
                        entry.status_code = status;
                    }
                    entry.response_cookies = response_cookies;
                    if fallback_reason.is_some() {
                        entry.fallback_reason = fallback_reason;
                    }
                    entry.completed = true;
                    completions.push(LaneCompletion { id, result });
                }
            }
        }
        Ok(completions)
    }

    fn wait(&mut self, timeout: Duration) -> Result<(), TransferError> {
        if !self.pending.is_empty() {
            return Ok(());
        }
        match self.event_rx.recv_timeout(timeout) {
            Ok(event) => {
                self.pending.push_back(event);
                Ok(())
            }
            Err(mpsc::RecvTimeoutError::Timeout) => Ok(()),
            Err(mpsc::RecvTimeoutError::Disconnected) => Ok(()),
        }
    }

    fn set_multiplexing(&mut self, enabled: bool) -> Result<(), TransferError> {
        self.pool.set_multiplex(enabled);
        Ok(())
    }

    fn reset_pool(&mut self) -> Result<(), TransferError> {
        for (_, mut entry) in self.lanes.drain() {
            Self::cancel_lane(&mut entry);
        }
        self.pool.reset();
        Ok(())
    }

    fn taint_pool(&mut self) {
        self.pool.taint();
    }
}

// ---------------------------------------------------------------------------
// Async lane driver

async fn run_lane(
    id: usize,
    request: BackendRequest,
    pool: Arc<SessionPool>,
    sem: Arc<Semaphore>,
    tx: mpsc::Sender<LaneEvent>,
    mut cancel_rx: oneshot::Receiver<()>,
) {
    let outcome = tokio::select! {
        biased;
        _ = &mut cancel_rx => return,
        res = execute_lane(id, &request, &pool, &sem, &tx) => res,
    };
    match outcome {
        Ok(done) => {
            let _ = tx.send(LaneEvent::Done {
                id,
                result: Ok(()),
                connections_opened: done.connections_opened,
                status: Some(done.status),
                response_cookies: done.response_cookies,
                fallback_reason: done.fallback_reason,
            });
        }
        Err(fail) => {
            let _ = tx.send(LaneEvent::Done {
                id,
                result: Err(fail.error),
                connections_opened: fail.connections_opened,
                status: fail.status,
                response_cookies: fail.response_cookies,
                fallback_reason: fail.fallback_reason,
            });
        }
    }
}

struct LaneDone {
    pub(super) connections_opened: u32,
    status: u32,
    response_cookies: Vec<String>,
    pub(super) fallback_reason: Option<&'static str>,
}

struct LaneFail {
    error: BackendError,
    pub(super) connections_opened: u32,
    status: Option<u32>,
    response_cookies: Vec<String>,
    pub(super) fallback_reason: Option<&'static str>,
}

impl From<BackendError> for LaneFail {
    fn from(error: BackendError) -> Self {
        Self {
            error,
            connections_opened: 0,
            status: None,
            response_cookies: Vec::new(),
            fallback_reason: None,
        }
    }
}

enum TransportConn {
    H1 {
        sender: hyper::client::conn::http1::SendRequest<Empty<Bytes>>,
        proxy_http: bool,
    },
    H2 {
        pooled: PooledH2,
    },
    H3 {
        pooled: PooledH3,
    },
}

struct AcquiredConn {
    conn: TransportConn,
    connections_opened: u32,
    fallback_reason: Option<&'static str>,
}

async fn execute_lane(
    id: usize,
    request: &BackendRequest,
    pool: &Arc<SessionPool>,
    sem: &Arc<Semaphore>,
    tx: &mpsc::Sender<LaneEvent>,
) -> Result<LaneDone, LaneFail> {
    if !matches!(request.url.scheme(), "http" | "https") {
        return Err(BackendError::Connect("URL scheme is not HTTP or HTTPS".into()).into());
    }
    let pool_gen = pool.current_gen();
    let is_https = request.url.scheme().eq_ignore_ascii_case("https");
    let h2c = !is_https && request.http2_prior_knowledge;
    let origin = OriginKey::from_url(&request.url, h2c)?;
    let use_multiplex = pool.is_multiplex() && request.pipewait;
    let can_reuse = !request.forbid_reuse && !pool.tainted.load(Ordering::Acquire);

    let acquired = acquire_connection(request, pool, &origin, use_multiplex, can_reuse).await?;
    let connections_opened = acquired.connections_opened;
    let fallback_reason = acquired.fallback_reason;

    match acquired.conn {
        TransportConn::H1 {
            mut sender,
            proxy_http,
        } => {
            let http_req = build_http_request(request, Version::HTTP_11, proxy_http)?;
            sender.ready().await.map_err(|e| LaneFail {
                error: BackendError::Transport(e.to_string()),
                connections_opened,
                status: None,
                response_cookies: Vec::new(),
                fallback_reason,
            })?;
            let resp = sender.send_request(http_req).await.map_err(|e| LaneFail {
                error: BackendError::Transport(e.to_string()),
                connections_opened,
                status: None,
                response_cookies: Vec::new(),
                fallback_reason,
            })?;
            let status = resp.status().as_u16() as u32;
            let protocol = match resp.version() {
                Version::HTTP_2 => Protocol::Http2,
                Version::HTTP_3 => Protocol::Http3,
                _ => Protocol::Http1,
            };
            let (parts, body) = resp.into_parts();
            let conn_close = parts
                .headers
                .get(http::header::CONNECTION)
                .and_then(|v| v.to_str().ok())
                .is_some_and(|v| {
                    v.split(',')
                        .any(|tok| tok.trim().eq_ignore_ascii_case("close"))
                });
            let cookies = process_response_head(
                id,
                request,
                pool,
                &origin,
                protocol,
                status,
                &parts.headers,
                connections_opened,
                fallback_reason,
                tx,
            )?;
            let keep_alive = finish_hyper_body(
                id,
                status,
                &parts.headers,
                request.allow_compression,
                body,
                sem,
                tx,
            )
            .await
            .map_err(|error| LaneFail {
                error,
                connections_opened,
                status: Some(status),
                response_cookies: cookies.clone(),
                fallback_reason,
            })?;
            if keep_alive && !conn_close && can_reuse && !proxy_http && request.proxy.is_none() {
                pool.put_h1(pool_gen, origin, sender);
            }
            Ok(LaneDone {
                connections_opened,
                status,
                response_cookies: cookies,
                fallback_reason,
            })
        }
        TransportConn::H2 { pooled } => {
            let mut lease = H2Lease::acquire(
                pooled,
                Arc::clone(pool),
                origin.clone(),
                pool_gen,
                can_reuse && request.proxy.is_none(),
            );
            let http_req = build_http_request(request, Version::HTTP_2, false)?;
            lease.pooled.sender.ready().await.map_err(|e| LaneFail {
                error: BackendError::Transport(e.to_string()),
                connections_opened,
                status: None,
                response_cookies: Vec::new(),
                fallback_reason,
            })?;
            let resp = lease
                .pooled
                .sender
                .send_request(http_req)
                .await
                .map_err(|e| LaneFail {
                    error: BackendError::Transport(e.to_string()),
                    connections_opened,
                    status: None,
                    response_cookies: Vec::new(),
                    fallback_reason,
                })?;
            let status = resp.status().as_u16() as u32;
            let (parts, body) = resp.into_parts();
            let cookies = process_response_head(
                id,
                request,
                pool,
                &origin,
                Protocol::Http2,
                status,
                &parts.headers,
                connections_opened,
                fallback_reason,
                tx,
            )?;
            let _ok_body = finish_hyper_body(
                id,
                status,
                &parts.headers,
                request.allow_compression,
                body,
                sem,
                tx,
            )
            .await
            .map_err(|error| LaneFail {
                error,
                connections_opened,
                status: Some(status),
                response_cookies: cookies.clone(),
                fallback_reason,
            })?;
            drop(lease);
            Ok(LaneDone {
                connections_opened,
                status,
                response_cookies: cookies,
                fallback_reason,
            })
        }
        TransportConn::H3 { mut pooled } => {
            let http_req = build_http_request(request, Version::HTTP_3, false)?.map(|_| ());
            let mut stream = pooled
                .sender
                .send_request(http_req)
                .await
                .map_err(|e| LaneFail {
                    error: BackendError::Transport(format!("HTTP/3 request failed: {e}")),
                    connections_opened,
                    status: None,
                    response_cookies: Vec::new(),
                    fallback_reason,
                })?;
            stream.finish().await.map_err(|e| LaneFail {
                error: BackendError::Transport(format!("HTTP/3 request finish failed: {e}")),
                connections_opened,
                status: None,
                response_cookies: Vec::new(),
                fallback_reason,
            })?;
            let resp = stream.recv_response().await.map_err(|e| LaneFail {
                error: BackendError::Transport(format!("HTTP/3 response failed: {e}")),
                connections_opened,
                status: None,
                response_cookies: Vec::new(),
                fallback_reason,
            })?;
            let status = resp.status().as_u16() as u32;
            let headers = resp.headers().clone();
            let cookies = process_response_head(
                id,
                request,
                pool,
                &origin,
                Protocol::Http3,
                status,
                &headers,
                connections_opened,
                fallback_reason,
                tx,
            )?;
            finish_h3_body(
                id,
                status,
                &headers,
                request.allow_compression,
                stream,
                sem,
                tx,
            )
            .await
            .map_err(|error| LaneFail {
                error,
                connections_opened,
                status: Some(status),
                response_cookies: cookies.clone(),
                fallback_reason,
            })?;
            if can_reuse && use_multiplex {
                pool.put_h3_shared(pool_gen, origin, pooled);
            }
            Ok(LaneDone {
                connections_opened,
                status,
                response_cookies: cookies,
                fallback_reason,
            })
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn process_response_head(
    id: usize,
    request: &BackendRequest,
    pool: &SessionPool,
    origin: &OriginKey,
    protocol: Protocol,
    status: u32,
    headers: &HeaderMap,
    connections_opened: u32,
    fallback_reason: Option<&'static str>,
    tx: &mpsc::Sender<LaneEvent>,
) -> Result<Vec<String>, LaneFail> {
    if origin.scheme == "https"
        && protocol != Protocol::Http3
        && !matches!(
            pool.h3_hint(origin),
            Some(H3Hint::Blocked { .. } | H3Hint::RaceLost { .. })
        )
        && let Some(alt) = headers
            .get("alt-svc")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| parse_alt_svc_h3(v, origin.port))
    {
        pool.set_h3_hint(
            origin.clone(),
            H3Hint::Available {
                port: alt.0,
                expires: Instant::now() + alt.1,
            },
        );
    }

    let mut lines = Vec::with_capacity(headers.len() + 2);
    let version_str = match protocol {
        Protocol::Http3 => "HTTP/3",
        Protocol::Http2 => "HTTP/2",
        Protocol::Http1 | Protocol::Unknown => "HTTP/1.1",
    };
    lines.push(format!("{version_str} {status}\r\n").into_bytes());
    let mut set_cookies = Vec::new();
    for (name, value) in headers {
        if let Ok(val_str) = value.to_str() {
            if name.as_str().eq_ignore_ascii_case("set-cookie") {
                set_cookies.push(val_str.to_owned());
            }
            lines.push(format!("{}: {val_str}\r\n", name.as_str()).into_bytes());
        }
    }
    lines.push(b"\r\n".to_vec());

    let merged_cookies = merge_set_cookies(&request.cookie_lines, &set_cookies, &request.url);

    let _ = tx.send(LaneEvent::Headers {
        id,
        lines,
        status,
        connections_opened,
        fallback_reason,
    });

    if status >= 400 {
        return Err(LaneFail {
            error: BackendError::HttpStatus {
                status,
                detail: format!("HTTP status {status}"),
            },
            connections_opened,
            status: Some(status),
            response_cookies: merged_cookies,
            fallback_reason,
        });
    }
    Ok(merged_cookies)
}

fn parse_alt_svc_h3(header: &str, default_port: u16) -> Option<(u16, Duration)> {
    for entry in header.split(',') {
        let mut parts = entry.split(';').map(str::trim);
        let proto_auth = parts.next()?;
        let (proto, authority) = proto_auth.split_once('=')?;
        if !proto.trim().eq_ignore_ascii_case("h3") {
            continue;
        }
        let authority = authority.trim().trim_matches('"');
        let port = if let Some((_, p)) = authority.rsplit_once(':') {
            p.parse::<u16>().ok().unwrap_or(default_port)
        } else {
            default_port
        };
        let mut max_age = H3_AVAILABLE_TTL;
        for param in parts {
            if let Some((k, v)) = param.split_once('=')
                && k.trim().eq_ignore_ascii_case("ma")
                && let Ok(secs) = v.trim().parse::<u64>()
            {
                max_age = Duration::from_secs(secs.min(86_400));
            }
        }
        return Some((port, max_age));
    }
    None
}

pub(super) fn is_redirect_status(status: u32) -> bool {
    matches!(status, 301 | 302 | 303 | 307 | 308)
}

fn build_http_request(
    request: &BackendRequest,
    version: Version,
    proxy_http: bool,
) -> Result<Request<Empty<Bytes>>, BackendError> {
    let uri_str = if version == Version::HTTP_11 && !proxy_http {
        let mut s = request.url.path().to_owned();
        if s.is_empty() {
            s.push('/');
        }
        if let Some(q) = request.url.query() {
            s.push('?');
            s.push_str(q);
        }
        s
    } else {
        let mut clean = request.url.clone();
        let _ = clean.set_username("");
        let _ = clean.set_password(None);
        clean.set_fragment(None);
        clean.into()
    };

    let uri: Uri = uri_str
        .parse()
        .map_err(|e| BackendError::Connect(format!("invalid request URI: {e}")))?;

    let mut builder = Request::builder().method(Method::GET).uri(uri);
    if version == Version::HTTP_11 {
        let host = request.url.host_str().unwrap_or_default();
        let host_header = match request.url.port() {
            Some(p) => format!("{host}:{p}"),
            None => host.to_owned(),
        };
        builder = builder.header(http::header::HOST, host_header);
    }

    let ua = request.user_agent.as_deref().unwrap_or("Fetchpath/2.0");
    builder = builder
        .header(http::header::USER_AGENT, ua)
        .header(http::header::ACCEPT, "*/*");

    if request.allow_compression {
        builder = builder.header(http::header::ACCEPT_ENCODING, "gzip, deflate, br");
    } else {
        builder = builder.header(http::header::ACCEPT_ENCODING, "identity");
    }

    if let Some(range) = &request.range {
        builder = builder.header(http::header::RANGE, format!("bytes={range}"));
    }
    if let Some(if_range) = &request.if_range {
        builder = builder.header(http::header::IF_RANGE, if_range.as_str());
    }
    if let Some(referer) = &request.referer {
        builder = builder.header(http::header::REFERER, referer.as_str());
    }
    if let Some(cookie_hdr) = cookie_header_for_url(&request.cookie_lines, &request.url) {
        builder = builder.header(http::header::COOKIE, cookie_hdr);
    }
    if !request.url.username().is_empty() || request.url.password().is_some() {
        let user = percent_encoding::percent_decode_str(request.url.username()).decode_utf8_lossy();
        let pass = request
            .url
            .password()
            .map(|p| percent_encoding::percent_decode_str(p).decode_utf8_lossy())
            .unwrap_or_default();
        let raw = format!("{user}:{pass}");
        builder = builder.header(
            http::header::AUTHORIZATION,
            format!("Basic {}", base64_encode(raw.as_bytes())),
        );
    }
    if proxy_http
        && let Some(proxy_raw) = &request.proxy
        && let Ok(proxy_url) = Url::parse(proxy_raw)
        && (!proxy_url.username().is_empty() || proxy_url.password().is_some())
    {
        let user = percent_encoding::percent_decode_str(proxy_url.username()).decode_utf8_lossy();
        let pass = proxy_url
            .password()
            .map(|p| percent_encoding::percent_decode_str(p).decode_utf8_lossy())
            .unwrap_or_default();
        let creds = format!("{user}:{pass}");
        builder = builder.header(
            http::header::PROXY_AUTHORIZATION,
            format!("Basic {}", base64_encode(creds.as_bytes())),
        );
    }
    for (name, value) in &request.custom_headers {
        let hn = HeaderName::from_bytes(name.as_bytes())
            .map_err(|_| BackendError::Transport("invalid custom header name".into()))?;
        let hv = HeaderValue::from_str(value)
            .map_err(|_| BackendError::Transport("invalid custom header value".into()))?;
        builder = builder.header(hn, hv);
    }

    builder
        .body(Empty::new())
        .map_err(|e| BackendError::Transport(format!("failed to build HTTP request: {e}")))
}

#[cfg(test)]
mod tests {
    use super::pool::{
        H2_SPEC_MIN_WINDOW_BYTES, H3_BLOCKED_TTL, H3_RACE_LOST_TTL, h1_max_buf_size,
        h2_window_sizes,
    };
    use super::*;
    use crate::ProtocolDecision;

    fn sample_request(url: &str) -> BackendRequest {
        BackendRequest {
            url: Url::parse(url).expect("valid test url"),
            range: None,
            if_range: None,
            allow_compression: false,
            user_agent: None,
            referer: None,
            cookie_lines: Vec::new(),
            custom_headers: Vec::new(),
            proxy: None,
            tls_ca_pem: None,
            http2_prior_knowledge: false,
            receive_buffer_bytes: 16_384,
            max_buffered_bytes: 32 * 1024 * 1024,
            max_concurrency: 8,
            fresh_connect: false,
            forbid_reuse: false,
            pipewait: true,
            decision: ProtocolDecision {
                preferred: Protocol::Http3,
                fallback_reasons: Vec::new(),
            },
        }
    }

    #[test]
    fn alt_svc_does_not_overwrite_active_h3_cooldown() {
        let pool = SessionPool::new(None);
        let request = sample_request("https://cdn.example.test/archive.tar.xz");
        let origin = OriginKey::from_url(&request.url, false).expect("origin");
        let mut headers = HeaderMap::new();
        headers.insert(
            HeaderName::from_static("alt-svc"),
            HeaderValue::from_static("h3=\":443\"; ma=86400"),
        );
        let (tx, _rx) = mpsc::channel();

        // Without an active cooldown, Alt-Svc records H3Hint::Available.
        assert!(
            process_response_head(
                0,
                &request,
                &pool,
                &origin,
                Protocol::Http2,
                200,
                &headers,
                1,
                None,
                &tx,
            )
            .is_ok()
        );
        assert!(matches!(
            pool.h3_hint(&origin),
            Some(H3Hint::Available { port: 443, .. })
        ));

        // Active RaceLost must not be overwritten by Alt-Svc.
        pool.set_h3_hint(
            origin.clone(),
            H3Hint::RaceLost {
                until: Instant::now() + H3_RACE_LOST_TTL,
            },
        );
        assert!(
            process_response_head(
                1,
                &request,
                &pool,
                &origin,
                Protocol::Http2,
                200,
                &headers,
                0,
                Some("http3_race_fallback_to_tcp"),
                &tx,
            )
            .is_ok()
        );
        assert!(matches!(
            pool.h3_hint(&origin),
            Some(H3Hint::RaceLost { .. })
        ));

        // Active Blocked must not be overwritten by Alt-Svc.
        pool.set_h3_hint(
            origin.clone(),
            H3Hint::Blocked {
                until: Instant::now() + H3_BLOCKED_TTL,
            },
        );
        assert!(
            process_response_head(
                2,
                &request,
                &pool,
                &origin,
                Protocol::Http2,
                200,
                &headers,
                0,
                Some("http3_udp_blocked_fallback"),
                &tx,
            )
            .is_ok()
        );
        assert!(matches!(
            pool.h3_hint(&origin),
            Some(H3Hint::Blocked { .. })
        ));
    }

    #[test]
    fn h2_windows_and_lane_permits_stay_bounded() {
        // Default 32 MiB budget: multiplexed caps at 16 MiB conn / 8 MiB stream.
        assert_eq!(
            h2_window_sizes(32 * 1024 * 1024, 8, true),
            (16 * 1024 * 1024, 8 * 1024 * 1024)
        );
        // Independent sockets divide half the buffer budget across max_concurrency.
        let (ind_conn, ind_stream) = h2_window_sizes(32 * 1024 * 1024, 8, false);
        assert_eq!((ind_conn, ind_stream), (2 * 1024 * 1024, 2 * 1024 * 1024));
        assert!((ind_conn as usize) * 8 <= 16 * 1024 * 1024);

        // Tight 1 MiB budget scales down proportionally without exceeding half_budget.
        assert_eq!(
            h2_window_sizes(1024 * 1024, 8, true),
            (512 * 1024, 256 * 1024)
        );
        assert_eq!(
            h2_window_sizes(1024 * 1024, 8, false),
            (64 * 1024, 64 * 1024)
        );
        assert_eq!(
            h2_window_sizes(256 * 1024, 8, false),
            (H2_SPEC_MIN_WINDOW_BYTES, H2_SPEC_MIN_WINDOW_BYTES)
        );

        assert_eq!(h1_max_buf_size(16_384), 64 * 1024);
        assert_eq!(h1_max_buf_size(1024 * 1024), 256 * 1024);
        assert_eq!(lane_channel_permits(16_384), 8);
        assert_eq!(lane_channel_permits(1024 * 1024), 64);
    }
}
