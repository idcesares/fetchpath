//! Pure-Rust async HTTP/1.1, HTTP/2, and HTTP/3 (QUIC) transport backend
//! built on `tokio`, `hyper`, `h2`, `quinn`/`h3`, and `rustls` with the OS
//! platform certificate verifier (FP-152).

use super::cookies::{cookie_header_for_url, merge_set_cookies};
use super::{
    BackendError, BackendLaneHandler, BackendRequest, DetachedLane, HttpBackendSession,
    LaneCompletion,
};
use crate::{ConnectionPartition, Protocol, TransferError};
use async_compression::tokio::bufread::{BrotliDecoder, GzipDecoder, ZlibDecoder};
use bytes::{Buf, Bytes};
use http::{HeaderMap, HeaderName, HeaderValue, Method, Request, Uri, Version};
use http_body_util::{BodyExt, Empty};
use hyper_util::rt::{TokioExecutor, TokioIo};
use rustls::ClientConfig;
use rustls::RootCertStore;
use rustls::client::Resumption;
use rustls::crypto::aws_lc_rs;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, ServerName};
use rustls_platform_verifier::Verifier;
use std::collections::{HashMap, VecDeque};
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, mpsc};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::runtime::{Builder, Runtime};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, oneshot};
use tokio::task::JoinHandle;
use tokio_rustls::TlsConnector;
use url::Url;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const HAPPY_EYEBALLS_DELAY: Duration = Duration::from_millis(250);
const H3_UNKNOWN_STAGGER: Duration = Duration::from_millis(75);
const H3_ADVERTISED_STAGGER: Duration = Duration::from_millis(150);
const H3_IDLE_TIMEOUT: Duration = Duration::from_secs(15);
const H3_AVAILABLE_TTL: Duration = Duration::from_secs(600);
const H3_BLOCKED_TTL: Duration = Duration::from_secs(300);
const H3_RACE_LOST_TTL: Duration = Duration::from_secs(30);
const H1_IDLE_TTL: Duration = Duration::from_secs(90);
const MAX_IDLE_H1_PER_ORIGIN: usize = 16;
const MAX_POOL_ORIGINS: usize = 64;
const MAX_REDIRECT_DRAIN_BYTES: usize = 64 * 1024;
const DECOMPRESS_CHUNK_BYTES: usize = 32 * 1024;
/// Fixed HTTP/2 flow-control window bounds for `hyper`/`h2` (FP-164).
///
/// In `hyper` 1.x, calling `initial_connection_window_size` or
/// `initial_stream_window_size` disables `adaptive_window` (and `adaptive_window`
/// alone starts at 64 KiB and ramps over many RTTs). Because `hyper`'s spawned
/// `conn.await` driver can buffer incoming DATA frames in `h2`'s `pending_recv`
/// up to the advertised window even while the lane task is backpressured, we
/// cap the advertised windows to at most half of `max_buffered_bytes` across
/// the active H2 connection budget (multiplexed: up to 16 MiB conn / 8 MiB
/// stream; independent sockets: divided by `max_concurrency`, capped at 4 MiB).
const H2_SPEC_MIN_WINDOW_BYTES: u32 = 65_535;
const H2_MAX_MULTIPLEX_CONNECTION_WINDOW_BYTES: u32 = 16 * 1024 * 1024;
const H2_MAX_MULTIPLEX_STREAM_WINDOW_BYTES: u32 = 8 * 1024 * 1024;
const H2_MAX_INDEPENDENT_WINDOW_BYTES: u32 = 4 * 1024 * 1024;
const H1_MIN_BUF_BYTES: usize = 64 * 1024;
const H1_MAX_BUF_BYTES: usize = 256 * 1024;

fn h2_window_sizes(
    max_buffered_bytes: usize,
    max_concurrency: usize,
    use_multiplex: bool,
) -> (u32, u32) {
    let half_budget = max_buffered_bytes / 2;
    if use_multiplex {
        let conn = half_budget.clamp(
            H2_SPEC_MIN_WINDOW_BYTES as usize,
            H2_MAX_MULTIPLEX_CONNECTION_WINDOW_BYTES as usize,
        ) as u32;
        let stream = (conn / 2).clamp(
            H2_SPEC_MIN_WINDOW_BYTES,
            H2_MAX_MULTIPLEX_STREAM_WINDOW_BYTES,
        );
        (conn, stream)
    } else {
        let per_conn = (half_budget / max_concurrency.max(1)).clamp(
            H2_SPEC_MIN_WINDOW_BYTES as usize,
            H2_MAX_INDEPENDENT_WINDOW_BYTES as usize,
        ) as u32;
        (per_conn, per_conn)
    }
}

fn h1_max_buf_size(receive_buffer_bytes: usize) -> usize {
    receive_buffer_bytes.clamp(H1_MIN_BUF_BYTES, H1_MAX_BUF_BYTES)
}

static RUNTIME: OnceLock<Result<Runtime, String>> = OnceLock::new();

fn runtime() -> Result<&'static Runtime, TransferError> {
    RUNTIME
        .get_or_init(|| {
            Builder::new_multi_thread()
                .enable_all()
                .worker_threads(4)
                .thread_name("fetchpath-http-rt")
                .build()
                .map_err(|e| e.to_string())
        })
        .as_ref()
        .map_err(|e| TransferError::Transport(format!("failed to start async HTTP runtime: {e}")))
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct OriginKey {
    scheme: String,
    host: String,
    port: u16,
    h2c: bool,
}

impl OriginKey {
    fn from_url(url: &Url, h2c: bool) -> Result<Self, BackendError> {
        let host = url
            .host_str()
            .ok_or_else(|| BackendError::Connect("URL missing host".into()))?
            .to_ascii_lowercase();
        let port = url
            .port_or_known_default()
            .ok_or_else(|| BackendError::Connect("URL missing port".into()))?;
        Ok(Self {
            scheme: url.scheme().to_ascii_lowercase(),
            host,
            port,
            h2c,
        })
    }
}

#[derive(Clone, Copy, Debug)]
enum H3Hint {
    Available {
        port: u16,
        expires: Instant,
    },
    /// Demonstrated QUIC/UDP failure (e.g., error/refusal/timeout).
    Blocked {
        until: Instant,
    },
    /// TCP+TLS won the Happy Eyeballs race while QUIC was still pending;
    /// uses a short cooldown so temporarily slow QUIC is not suppressed for
    /// minutes while still avoiding per-lane race stalls on blackholed UDP.
    RaceLost {
        until: Instant,
    },
}

struct PooledH1 {
    sender: hyper::client::conn::http1::SendRequest<Empty<Bytes>>,
    idle_since: Instant,
}

#[derive(Clone)]
struct PooledH2 {
    sender: hyper::client::conn::http2::SendRequest<Empty<Bytes>>,
    in_flight: Arc<std::sync::atomic::AtomicUsize>,
}

impl PooledH2 {
    fn new(sender: hyper::client::conn::http2::SendRequest<Empty<Bytes>>) -> Self {
        Self {
            sender,
            in_flight: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        }
    }
}

struct H2Lease {
    pooled: PooledH2,
    pool: Arc<SessionPool>,
    origin: OriginKey,
    pool_gen: u64,
    can_reuse: bool,
}

impl H2Lease {
    fn acquire(
        pooled: PooledH2,
        pool: Arc<SessionPool>,
        origin: OriginKey,
        pool_gen: u64,
        can_reuse: bool,
    ) -> Self {
        pooled.in_flight.fetch_add(1, Ordering::AcqRel);
        Self {
            pooled,
            pool,
            origin,
            pool_gen,
            can_reuse,
        }
    }
}

impl Drop for H2Lease {
    fn drop(&mut self) {
        let prev = self.pooled.in_flight.fetch_sub(1, Ordering::AcqRel);
        if prev == 1 && self.can_reuse && !self.pooled.sender.is_closed() {
            if !self.pool.is_multiplex() {
                self.pool.put_h2_independent(
                    self.pool_gen,
                    self.origin.clone(),
                    self.pooled.clone(),
                );
            } else {
                self.pool
                    .put_h2_shared(self.pool_gen, self.origin.clone(), self.pooled.clone());
            }
        }
    }
}

#[derive(Clone)]
struct PooledH3 {
    sender: h3::client::SendRequest<h3_quinn::OpenStreams, Bytes>,
    conn: quinn::Connection,
    _endpoint: Arc<quinn::Endpoint>,
}

/// Partition-scoped connection, TLS session, and Alt-Svc/H3 hint pool stored
/// inside [`ConnectionPartition`] for the pure-Rust backend (FP-151 + FP-152).
#[derive(Default)]
pub(crate) struct RustPartitionPool {
    tcp_tls: OnceLock<Result<Arc<ClientConfig>, String>>,
    quic_tls: OnceLock<Result<Arc<ClientConfig>, String>>,
    h1_idle: Mutex<HashMap<OriginKey, Vec<PooledH1>>>,
    h2_shared: Mutex<HashMap<OriginKey, PooledH2>>,
    h3_shared: Mutex<HashMap<OriginKey, PooledH3>>,
    h3_hints: Mutex<HashMap<OriginKey, H3Hint>>,
}

impl RustPartitionPool {
    fn tcp_tls_config(&self) -> Result<Arc<ClientConfig>, BackendError> {
        self.tcp_tls
            .get_or_init(|| build_tls_config(None, true, false).map_err(|e| e.to_string()))
            .as_ref()
            .map(Arc::clone)
            .map_err(|e| BackendError::Tls(e.clone()))
    }

    fn quic_tls_config(&self) -> Result<Arc<ClientConfig>, BackendError> {
        self.quic_tls
            .get_or_init(|| build_tls_config(None, true, true).map_err(|e| e.to_string()))
            .as_ref()
            .map(Arc::clone)
            .map_err(|e| BackendError::Tls(e.clone()))
    }

    fn take_h1(
        &self,
        key: &OriginKey,
    ) -> Option<hyper::client::conn::http1::SendRequest<Empty<Bytes>>> {
        let mut map = self.h1_idle.lock().unwrap_or_else(|e| e.into_inner());
        let list = map.get_mut(key)?;
        let now = Instant::now();
        while let Some(entry) = list.pop() {
            if now.duration_since(entry.idle_since) <= H1_IDLE_TTL && entry.sender.is_ready() {
                return Some(entry.sender);
            }
        }
        None
    }

    fn put_h1(
        &self,
        key: OriginKey,
        sender: hyper::client::conn::http1::SendRequest<Empty<Bytes>>,
    ) {
        if !sender.is_ready() {
            return;
        }
        let mut map = self.h1_idle.lock().unwrap_or_else(|e| e.into_inner());
        if map.len() >= MAX_POOL_ORIGINS && !map.contains_key(&key) {
            return;
        }
        let list = map.entry(key).or_default();
        if list.len() < MAX_IDLE_H1_PER_ORIGIN {
            list.push(PooledH1 {
                sender,
                idle_since: Instant::now(),
            });
        }
    }

    fn get_h2(&self, key: &OriginKey) -> Option<PooledH2> {
        let mut map = self.h2_shared.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = map.get(key) {
            if !entry.sender.is_closed() {
                return Some(entry.clone());
            }
            map.remove(key);
        }
        None
    }

    fn put_h2(&self, key: OriginKey, entry: PooledH2) {
        if entry.sender.is_closed() {
            return;
        }
        let mut map = self.h2_shared.lock().unwrap_or_else(|e| e.into_inner());
        if map.len() >= MAX_POOL_ORIGINS && !map.contains_key(&key) {
            return;
        }
        map.insert(key, entry);
    }

    fn get_h3(&self, key: &OriginKey) -> Option<PooledH3> {
        let mut map = self.h3_shared.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = map.get(key) {
            if entry.conn.close_reason().is_none() {
                return Some(entry.clone());
            }
            map.remove(key);
        }
        None
    }

    fn put_h3(&self, key: OriginKey, entry: PooledH3) {
        if entry.conn.close_reason().is_some() {
            return;
        }
        let mut map = self.h3_shared.lock().unwrap_or_else(|e| e.into_inner());
        if map.len() >= MAX_POOL_ORIGINS && !map.contains_key(&key) {
            return;
        }
        map.insert(key, entry);
    }

    fn h3_hint(&self, key: &OriginKey) -> Option<H3Hint> {
        let mut map = self.h3_hints.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        match map.get(key).copied() {
            Some(hint @ H3Hint::Available { expires, .. }) if now < expires => Some(hint),
            Some(hint @ H3Hint::Blocked { until }) if now < until => Some(hint),
            Some(hint @ H3Hint::RaceLost { until }) if now < until => Some(hint),
            Some(_) => {
                map.remove(key);
                None
            }
            None => None,
        }
    }

    fn set_h3_hint(&self, key: OriginKey, hint: H3Hint) {
        let mut map = self.h3_hints.lock().unwrap_or_else(|e| e.into_inner());
        if map.len() >= MAX_POOL_ORIGINS && !map.contains_key(&key) {
            return;
        }
        map.insert(key, hint);
    }
}

struct SessionPool {
    partition: Option<Arc<ConnectionPartition>>,
    tainted: AtomicBool,
    multiplex: AtomicBool,
    generation: AtomicU64,
    local_h1_idle: Mutex<HashMap<OriginKey, Vec<PooledH1>>>,
    local_h2_shared: Mutex<HashMap<OriginKey, PooledH2>>,
    local_h2_independent: Mutex<HashMap<OriginKey, Vec<PooledH2>>>,
    local_h3_shared: Mutex<HashMap<OriginKey, PooledH3>>,
    local_h3_hints: Mutex<HashMap<OriginKey, H3Hint>>,
    connect_locks: Mutex<HashMap<OriginKey, Arc<tokio::sync::Mutex<()>>>>,
}

impl SessionPool {
    fn new(partition: Option<Arc<ConnectionPartition>>) -> Self {
        Self {
            partition,
            tainted: AtomicBool::new(false),
            multiplex: AtomicBool::new(true),
            generation: AtomicU64::new(0),
            local_h1_idle: Mutex::new(HashMap::new()),
            local_h2_shared: Mutex::new(HashMap::new()),
            local_h2_independent: Mutex::new(HashMap::new()),
            local_h3_shared: Mutex::new(HashMap::new()),
            local_h3_hints: Mutex::new(HashMap::new()),
            connect_locks: Mutex::new(HashMap::new()),
        }
    }

    fn connect_lock(&self, key: &OriginKey) -> Arc<tokio::sync::Mutex<()>> {
        let mut locks = self.connect_locks.lock().unwrap_or_else(|e| e.into_inner());
        Arc::clone(
            locks
                .entry(key.clone())
                .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(()))),
        )
    }

    fn shared_pool(&self) -> Option<&RustPartitionPool> {
        if self.tainted.load(Ordering::Acquire) {
            return None;
        }
        self.partition.as_ref().map(|p| p.rust_pool())
    }

    fn current_gen(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    fn is_multiplex(&self) -> bool {
        self.multiplex.load(Ordering::Acquire)
    }

    fn set_multiplex(&self, enabled: bool) {
        self.multiplex.store(enabled, Ordering::Release);
        if !enabled {
            // Stop sharing the previous multiplexed H2 socket so active lanes
            // transitioning to independent mode return it to the exclusive
            // independent-socket list when their current claim completes.
            self.local_h2_shared
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clear();
        }
    }

    fn taint(&self) {
        self.tainted.store(true, Ordering::Release);
    }

    fn reset(&self) {
        self.generation.fetch_add(1, Ordering::AcqRel);
        self.multiplex.store(true, Ordering::Release);
        self.local_h1_idle
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.local_h2_shared
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.local_h2_independent
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.local_h3_shared
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }

    fn flush_to_partition(&self) {
        if self.tainted.load(Ordering::Acquire) || std::thread::panicking() {
            return;
        }
        let Some(part) = self.partition.as_ref().map(|p| p.rust_pool()) else {
            return;
        };
        for (k, mut list) in self
            .local_h1_idle
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .drain()
        {
            for entry in list.drain(..) {
                part.put_h1(k.clone(), entry.sender);
            }
        }
        for (k, entry) in self
            .local_h2_shared
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .drain()
        {
            part.put_h2(k, entry);
        }
        for (k, entry) in self
            .local_h3_shared
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .drain()
        {
            part.put_h3(k, entry);
        }
        for (k, hint) in self
            .local_h3_hints
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .drain()
        {
            part.set_h3_hint(k, hint);
        }
    }

    fn tcp_tls_config(
        &self,
        custom_ca_pem: Option<&[u8]>,
    ) -> Result<Arc<ClientConfig>, BackendError> {
        if let Some(pem) = custom_ca_pem {
            return build_tls_config(Some(pem), false, false);
        }
        if let Some(shared) = self.shared_pool() {
            return shared.tcp_tls_config();
        }
        build_tls_config(None, false, false)
    }

    fn quic_tls_config(
        &self,
        custom_ca_pem: Option<&[u8]>,
    ) -> Result<Arc<ClientConfig>, BackendError> {
        if let Some(pem) = custom_ca_pem {
            return build_tls_config(Some(pem), false, true);
        }
        if let Some(shared) = self.shared_pool() {
            return shared.quic_tls_config();
        }
        build_tls_config(None, false, true)
    }

    fn h3_hint(&self, key: &OriginKey) -> Option<H3Hint> {
        let now = Instant::now();
        {
            let mut local = self
                .local_h3_hints
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(hint) = local.get(key).copied() {
                match hint {
                    H3Hint::Available { expires, .. } if now < expires => return Some(hint),
                    H3Hint::Blocked { until } if now < until => return Some(hint),
                    H3Hint::RaceLost { until } if now < until => return Some(hint),
                    _ => {
                        local.remove(key);
                    }
                }
            }
        }
        self.shared_pool().and_then(|p| p.h3_hint(key))
    }

    fn set_h3_hint(&self, key: OriginKey, hint: H3Hint) {
        self.local_h3_hints
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(key.clone(), hint);
        if let Some(shared) = self.shared_pool() {
            shared.set_h3_hint(key, hint);
        }
    }

    fn take_h1(
        &self,
        key: &OriginKey,
    ) -> Option<hyper::client::conn::http1::SendRequest<Empty<Bytes>>> {
        {
            let mut local = self.local_h1_idle.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(list) = local.get_mut(key) {
                let now = Instant::now();
                while let Some(entry) = list.pop() {
                    if now.duration_since(entry.idle_since) <= H1_IDLE_TTL
                        && entry.sender.is_ready()
                    {
                        return Some(entry.sender);
                    }
                }
            }
        }
        self.shared_pool().and_then(|p| p.take_h1(key))
    }

    fn put_h1(
        &self,
        pool_gen: u64,
        key: OriginKey,
        sender: hyper::client::conn::http1::SendRequest<Empty<Bytes>>,
    ) {
        if self.current_gen() != pool_gen || !sender.is_ready() {
            return;
        }
        let mut local = self.local_h1_idle.lock().unwrap_or_else(|e| e.into_inner());
        let list = local.entry(key).or_default();
        if list.len() < MAX_IDLE_H1_PER_ORIGIN {
            list.push(PooledH1 {
                sender,
                idle_since: Instant::now(),
            });
        }
    }

    fn get_h2_shared(&self, key: &OriginKey) -> Option<PooledH2> {
        {
            let mut local = self
                .local_h2_shared
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(entry) = local.get(key) {
                if !entry.sender.is_closed() {
                    return Some(entry.clone());
                }
                local.remove(key);
            }
        }
        self.shared_pool().and_then(|p| p.get_h2(key))
    }

    fn put_h2_shared(&self, pool_gen: u64, key: OriginKey, entry: PooledH2) {
        if self.current_gen() != pool_gen || entry.sender.is_closed() {
            return;
        }
        self.local_h2_shared
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(key, entry);
    }

    fn take_h2_independent(&self, key: &OriginKey) -> Option<PooledH2> {
        let mut local = self
            .local_h2_independent
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let list = local.get_mut(key)?;
        while let Some(entry) = list.pop() {
            if !entry.sender.is_closed() {
                return Some(entry);
            }
        }
        None
    }

    fn put_h2_independent(&self, pool_gen: u64, key: OriginKey, entry: PooledH2) {
        if self.current_gen() != pool_gen || entry.sender.is_closed() {
            return;
        }
        let mut local = self
            .local_h2_independent
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let list = local.entry(key).or_default();
        if list.len() < MAX_IDLE_H1_PER_ORIGIN {
            list.push(entry);
        }
    }

    fn get_h3_shared(&self, key: &OriginKey) -> Option<PooledH3> {
        {
            let mut local = self
                .local_h3_shared
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(entry) = local.get(key) {
                if entry.conn.close_reason().is_none() {
                    return Some(entry.clone());
                }
                local.remove(key);
            }
        }
        self.shared_pool().and_then(|p| p.get_h3(key))
    }

    fn put_h3_shared(&self, pool_gen: u64, key: OriginKey, entry: PooledH3) {
        if self.current_gen() != pool_gen || entry.conn.close_reason().is_some() {
            return;
        }
        self.local_h3_shared
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(key, entry);
    }
}

fn build_tls_config(
    custom_ca_pem: Option<&[u8]>,
    allow_resumption: bool,
    quic_only: bool,
) -> Result<Arc<ClientConfig>, BackendError> {
    let alpn = if quic_only {
        vec![b"h3".to_vec()]
    } else {
        vec![b"h2".to_vec(), b"http/1.1".to_vec()]
    };
    build_tls_config_with_alpn(custom_ca_pem, allow_resumption, quic_only, alpn)
}

fn build_tls_config_with_alpn(
    custom_ca_pem: Option<&[u8]>,
    allow_resumption: bool,
    quic_only: bool,
    alpn_protocols: Vec<Vec<u8>>,
) -> Result<Arc<ClientConfig>, BackendError> {
    let provider = Arc::new(aws_lc_rs::default_provider());
    let builder = if quic_only {
        ClientConfig::builder_with_provider(Arc::clone(&provider))
            .with_protocol_versions(&[&rustls::version::TLS13])
            .map_err(|e| BackendError::Tls(format!("TLS 1.3 setup failed: {e}")))?
    } else {
        ClientConfig::builder_with_provider(Arc::clone(&provider))
            .with_safe_default_protocol_versions()
            .map_err(|e| BackendError::Tls(format!("TLS setup failed: {e}")))?
    };

    let mut config = if let Some(pem) = custom_ca_pem {
        let certs: Vec<CertificateDer<'static>> = CertificateDer::pem_slice_iter(pem)
            .collect::<Result<_, _>>()
            .map_err(|e| BackendError::Tls(format!("invalid TLS CA PEM: {e}")))?;
        if certs.is_empty() {
            return Err(BackendError::Tls(
                "TLS CA PEM contains no certificates".into(),
            ));
        }
        let mut roots = RootCertStore::empty();
        for cert in certs {
            roots
                .add(cert)
                .map_err(|e| BackendError::Tls(format!("invalid CA certificate: {e}")))?;
        }
        builder.with_root_certificates(roots).with_no_client_auth()
    } else {
        let verifier = Verifier::new(provider)
            .map_err(|e| BackendError::Tls(format!("OS certificate verifier failed: {e}")))?;
        builder
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(verifier))
            .with_no_client_auth()
    };

    config.alpn_protocols = alpn_protocols;
    config.resumption = if allow_resumption {
        Resumption::in_memory_sessions(256)
    } else {
        Resumption::disabled()
    };
    Ok(Arc::new(config))
}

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
    connections_opened: u32,
    status_code: Option<u32>,
    response_cookies: Vec<String>,
    fallback_reason: Option<&'static str>,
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
    connections_opened: u32,
    status: u32,
    response_cookies: Vec<String>,
    fallback_reason: Option<&'static str>,
}

struct LaneFail {
    error: BackendError,
    connections_opened: u32,
    status: Option<u32>,
    response_cookies: Vec<String>,
    fallback_reason: Option<&'static str>,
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

async fn finish_hyper_body(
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

async fn finish_h3_body(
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

fn is_redirect_status(status: u32) -> bool {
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

// ---------------------------------------------------------------------------
// Connection acquisition, Happy Eyeballs v2, proxy dialing, and H3 race

async fn acquire_connection(
    request: &BackendRequest,
    pool: &Arc<SessionPool>,
    origin: &OriginKey,
    use_multiplex: bool,
    can_reuse: bool,
) -> Result<AcquiredConn, BackendError> {
    if let Some(proxy_url) = &request.proxy {
        return connect_via_proxy(request, pool, origin, proxy_url).await;
    }

    let fresh = request.fresh_connect || !can_reuse;

    // Coalesce concurrent initial dials to the same origin when multiplexing
    // (pipewait) is enabled so simultaneous lanes share one H2/H3 connection
    // instead of opening duplicate sockets in parallel.
    let _single_flight = if !fresh && use_multiplex && (origin.scheme == "https" || origin.h2c) {
        Some(pool.connect_lock(origin).lock_owned().await)
    } else {
        None
    };

    if !fresh {
        if origin.scheme == "https" {
            if use_multiplex {
                if let Some(h3) = pool.get_h3_shared(origin) {
                    return Ok(AcquiredConn {
                        conn: TransportConn::H3 { pooled: h3 },
                        connections_opened: 0,
                        fallback_reason: None,
                    });
                }
                let h3_available = matches!(pool.h3_hint(origin), Some(H3Hint::Available { .. }));
                if !h3_available {
                    if let Some(h2) = pool.get_h2_shared(origin) {
                        return Ok(AcquiredConn {
                            conn: TransportConn::H2 { pooled: h2 },
                            connections_opened: 0,
                            fallback_reason: None,
                        });
                    }
                    if let Some(h1) = pool.take_h1(origin) {
                        return Ok(AcquiredConn {
                            conn: TransportConn::H1 {
                                sender: h1,
                                proxy_http: false,
                            },
                            connections_opened: 0,
                            fallback_reason: None,
                        });
                    }
                }
            } else if let Some(h2) = pool.take_h2_independent(origin) {
                return Ok(AcquiredConn {
                    conn: TransportConn::H2 { pooled: h2 },
                    connections_opened: 0,
                    fallback_reason: None,
                });
            }
        } else if origin.h2c {
            if use_multiplex {
                if let Some(h2) = pool.get_h2_shared(origin) {
                    return Ok(AcquiredConn {
                        conn: TransportConn::H2 { pooled: h2 },
                        connections_opened: 0,
                        fallback_reason: None,
                    });
                }
            } else if let Some(h2) = pool.take_h2_independent(origin) {
                return Ok(AcquiredConn {
                    conn: TransportConn::H2 { pooled: h2 },
                    connections_opened: 0,
                    fallback_reason: None,
                });
            }
        } else if let Some(h1) = pool.take_h1(origin) {
            return Ok(AcquiredConn {
                conn: TransportConn::H1 {
                    sender: h1,
                    proxy_http: false,
                },
                connections_opened: 0,
                fallback_reason: None,
            });
        }
    }

    if origin.scheme == "https" {
        return connect_https_with_h3_race(request, pool, origin, use_multiplex).await;
    }

    // Cleartext HTTP/1.1 or h2c prior knowledge.
    let stream = connect_happy_eyeballs(&origin.host, origin.port).await?;
    if origin.h2c {
        let (conn_win, stream_win) = h2_window_sizes(
            request.max_buffered_bytes,
            request.max_concurrency,
            use_multiplex,
        );
        let pooled = PooledH2::new(handshake_h2(stream, conn_win, stream_win).await?);
        if use_multiplex && can_reuse {
            pool.put_h2_shared(pool.current_gen(), origin.clone(), pooled.clone());
        }
        Ok(AcquiredConn {
            conn: TransportConn::H2 { pooled },
            connections_opened: 1,
            fallback_reason: None,
        })
    } else {
        let sender = handshake_h1(stream, request.receive_buffer_bytes).await?;
        Ok(AcquiredConn {
            conn: TransportConn::H1 {
                sender,
                proxy_http: false,
            },
            connections_opened: 1,
            fallback_reason: None,
        })
    }
}

async fn connect_https_with_h3_race(
    request: &BackendRequest,
    pool: &Arc<SessionPool>,
    origin: &OriginKey,
    use_multiplex: bool,
) -> Result<AcquiredConn, BackendError> {
    let want_h3 = request.decision.preferred == Protocol::Http3 && !request.http2_prior_knowledge;
    let hint = pool.h3_hint(origin);
    let skip_h3 = matches!(hint, Some(H3Hint::Blocked { .. } | H3Hint::RaceLost { .. }));

    if !want_h3 || skip_h3 {
        let fallback_reason = match (want_h3, hint) {
            (true, Some(H3Hint::Blocked { .. })) => Some("http3_udp_blocked_fallback"),
            (true, Some(H3Hint::RaceLost { .. })) => Some("http3_race_fallback_to_tcp"),
            _ => None,
        };
        let conn = connect_https_tcp(request, pool, origin, use_multiplex).await?;
        return Ok(AcquiredConn {
            conn,
            connections_opened: 1,
            fallback_reason,
        });
    }

    let (h3_port, stagger) = match hint {
        Some(H3Hint::Available { port, .. }) => (port, H3_ADVERTISED_STAGGER),
        _ => (origin.port, H3_UNKNOWN_STAGGER),
    };

    let quic_fut = connect_h3(request, pool, &origin.host, h3_port);
    tokio::pin!(quic_fut);

    // Give QUIC a brief head start (75 ms on unknown origins, 150 ms when
    // Alt-Svc advertised H3) before starting TCP+TLS so healthy H3 origins
    // avoid opening an extra TCP socket while blocked-UDP paths fall back
    // promptly without waiting for QUIC's idle timer.
    let quic_early = tokio::select! {
        res = &mut quic_fut => Some(res),
        _ = tokio::time::sleep(stagger) => None,
    };

    if let Some(Ok(pooled)) = quic_early {
        pool.set_h3_hint(
            origin.clone(),
            H3Hint::Available {
                port: h3_port,
                expires: Instant::now() + H3_AVAILABLE_TTL,
            },
        );
        if use_multiplex && !request.forbid_reuse && !pool.tainted.load(Ordering::Acquire) {
            pool.put_h3_shared(pool.current_gen(), origin.clone(), pooled.clone());
        }
        return Ok(AcquiredConn {
            conn: TransportConn::H3 { pooled },
            connections_opened: 1,
            fallback_reason: None,
        });
    }

    if let Some(Err(quic_err)) = quic_early {
        // QUIC failed fast (e.g., ICMP port unreachable / handshake failure).
        pool.set_h3_hint(
            origin.clone(),
            H3Hint::Blocked {
                until: Instant::now() + H3_BLOCKED_TTL,
            },
        );
        return match connect_https_tcp(request, pool, origin, use_multiplex).await {
            Ok(conn) => Ok(AcquiredConn {
                conn,
                connections_opened: 1,
                fallback_reason: Some("http3_udp_blocked_fallback"),
            }),
            Err(tcp_err) => {
                // Prefer TLS error if either path saw a certificate/TLS failure.
                if matches!(quic_err, BackendError::Tls(_))
                    && !matches!(tcp_err, BackendError::Tls(_))
                {
                    Err(quic_err)
                } else {
                    Err(tcp_err)
                }
            }
        };
    }

    // Stagger elapsed while QUIC is still handshaking: race TCP+TLS alongside QUIC.
    let tcp_fut = connect_https_tcp(request, pool, origin, use_multiplex);
    tokio::pin!(tcp_fut);

    tokio::select! {
        quic_res = &mut quic_fut => {
            match quic_res {
                Ok(pooled) => {
                    pool.set_h3_hint(
                        origin.clone(),
                        H3Hint::Available {
                            port: h3_port,
                            expires: Instant::now() + H3_AVAILABLE_TTL,
                        },
                    );
                    if use_multiplex && !request.forbid_reuse && !pool.tainted.load(Ordering::Acquire) {
                        pool.put_h3_shared(pool.current_gen(), origin.clone(), pooled.clone());
                    }
                    Ok(AcquiredConn {
                        conn: TransportConn::H3 { pooled },
                        connections_opened: 1,
                        fallback_reason: None,
                    })
                }
                Err(quic_err) => {
                    pool.set_h3_hint(
                        origin.clone(),
                        H3Hint::Blocked {
                            until: Instant::now() + H3_BLOCKED_TTL,
                        },
                    );
                    match tcp_fut.await {
                        Ok(conn) => Ok(AcquiredConn {
                            conn,
                            connections_opened: 1,
                            fallback_reason: Some("http3_udp_blocked_fallback"),
                        }),
                        Err(tcp_err) => {
                            if matches!(quic_err, BackendError::Tls(_)) && !matches!(tcp_err, BackendError::Tls(_)) {
                                Err(quic_err)
                            } else {
                                Err(tcp_err)
                            }
                        }
                    }
                }
            }
        }
        tcp_res = &mut tcp_fut => {
            match tcp_res {
                Ok(conn) => {
                    // TCP+TLS won while QUIC was still handshaking: do not
                    // conflate a race loss with demonstrated UDP blockage;
                    // apply a short cooldown and report the race fallback
                    // honestly.
                    pool.set_h3_hint(
                        origin.clone(),
                        H3Hint::RaceLost {
                            until: Instant::now() + H3_RACE_LOST_TTL,
                        },
                    );
                    Ok(AcquiredConn {
                        conn,
                        connections_opened: 1,
                        fallback_reason: Some("http3_race_fallback_to_tcp"),
                    })
                }
                Err(tcp_err) => {
                    // TCP failed (e.g., H3-only server with TCP closed): let QUIC finish!
                    match tokio::time::timeout(Duration::from_secs(5), quic_fut).await {
                        Ok(Ok(pooled)) => {
                            pool.set_h3_hint(
                                origin.clone(),
                                H3Hint::Available {
                                    port: h3_port,
                                    expires: Instant::now() + H3_AVAILABLE_TTL,
                                },
                            );
                            if use_multiplex && !request.forbid_reuse && !pool.tainted.load(Ordering::Acquire) {
                                pool.put_h3_shared(pool.current_gen(), origin.clone(), pooled.clone());
                            }
                            Ok(AcquiredConn {
                                conn: TransportConn::H3 { pooled },
                                connections_opened: 1,
                                fallback_reason: None,
                            })
                        }
                        Ok(Err(quic_err)) => {
                            if matches!(quic_err, BackendError::Tls(_)) && !matches!(tcp_err, BackendError::Tls(_)) {
                                Err(quic_err)
                            } else {
                                Err(tcp_err)
                            }
                        }
                        Err(_) => Err(tcp_err),
                    }
                }
            }
        }
    }
}

async fn connect_https_tcp(
    request: &BackendRequest,
    pool: &Arc<SessionPool>,
    origin: &OriginKey,
    use_multiplex: bool,
) -> Result<TransportConn, BackendError> {
    let tcp = connect_happy_eyeballs(&origin.host, origin.port).await?;
    upgrade_tls_and_handshake(tcp, request, pool, origin, use_multiplex).await
}

async fn upgrade_tls_and_handshake<S>(
    stream: S,
    request: &BackendRequest,
    pool: &Arc<SessionPool>,
    origin: &OriginKey,
    use_multiplex: bool,
) -> Result<TransportConn, BackendError>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let tls_config = pool.tcp_tls_config(request.tls_ca_pem.as_deref())?;
    let server_name = server_name_for(&origin.host)?;
    let connector = TlsConnector::from(tls_config);
    let tls_stream = tokio::time::timeout(CONNECT_TIMEOUT, connector.connect(server_name, stream))
        .await
        .map_err(|_| BackendError::Tls("TLS handshake timed out".into()))?
        .map_err(|e| BackendError::Tls(format!("TLS handshake failed: {e}")))?;

    let negotiated_h2 = tls_stream.get_ref().1.alpn_protocol() == Some(b"h2".as_slice());
    if negotiated_h2 {
        let (conn_win, stream_win) = h2_window_sizes(
            request.max_buffered_bytes,
            request.max_concurrency,
            use_multiplex,
        );
        let pooled = PooledH2::new(handshake_h2(tls_stream, conn_win, stream_win).await?);
        if use_multiplex && !request.forbid_reuse && !pool.tainted.load(Ordering::Acquire) {
            pool.put_h2_shared(pool.current_gen(), origin.clone(), pooled.clone());
        }
        Ok(TransportConn::H2 { pooled })
    } else {
        let sender = handshake_h1(tls_stream, request.receive_buffer_bytes).await?;
        Ok(TransportConn::H1 {
            sender,
            proxy_http: false,
        })
    }
}

async fn connect_h3(
    request: &BackendRequest,
    pool: &SessionPool,
    host: &str,
    port: u16,
) -> Result<PooledH3, BackendError> {
    let addrs = resolve_interleaved(host, port).await?;
    let tls_config = pool.quic_tls_config(request.tls_ca_pem.as_deref())?;
    let quic_crypto = quinn::crypto::rustls::QuicClientConfig::try_from(tls_config)
        .map_err(|e| BackendError::Tls(format!("QUIC TLS config failed: {e}")))?;
    let mut client_cfg = quinn::ClientConfig::new(Arc::new(quic_crypto));
    let mut transport = quinn::TransportConfig::default();
    if let Ok(idle) = H3_IDLE_TIMEOUT.try_into() {
        transport.max_idle_timeout(Some(idle));
    }
    client_cfg.transport_config(Arc::new(transport));

    let sni = host.trim_start_matches('[').trim_end_matches(']');
    let mut last_err = BackendError::Connect("no UDP addresses resolved".into());
    for addr in addrs {
        let bind_addr: SocketAddr = match addr {
            SocketAddr::V4(_) => SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0),
            SocketAddr::V6(_) => SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), 0),
        };
        let mut endpoint = match quinn::Endpoint::client(bind_addr) {
            Ok(ep) => ep,
            Err(e) => {
                last_err = BackendError::Connect(format!("UDP socket bind failed: {e}"));
                continue;
            }
        };
        endpoint.set_default_client_config(client_cfg.clone());
        let connecting = match endpoint.connect(addr, sni) {
            Ok(c) => c,
            Err(e) => {
                last_err = BackendError::Connect(format!("QUIC connect failed: {e}"));
                continue;
            }
        };
        match tokio::time::timeout(Duration::from_secs(5), connecting).await {
            Ok(Ok(conn)) => {
                let h3_conn = h3_quinn::Connection::new(conn.clone());
                let (mut driver, send_request) = h3::client::new(h3_conn).await.map_err(|e| {
                    BackendError::Transport(format!("HTTP/3 handshake failed: {e}"))
                })?;
                tokio::spawn(async move {
                    let _ = std::future::poll_fn(|cx| driver.poll_close(cx)).await;
                });
                return Ok(PooledH3 {
                    sender: send_request,
                    conn,
                    _endpoint: Arc::new(endpoint),
                });
            }
            Ok(Err(e)) => {
                let msg = e.to_string();
                let lower = msg.to_ascii_lowercase();
                if lower.contains("certificate")
                    || lower.contains("crypto")
                    || lower.contains("tls")
                    || lower.contains("unknown issuer")
                {
                    return Err(BackendError::Tls(format!(
                        "QUIC TLS verification failed: {msg}"
                    )));
                }
                last_err = BackendError::Connect(format!("QUIC handshake failed: {msg}"));
            }
            Err(_) => {
                last_err = BackendError::Connect("QUIC handshake timed out".into());
            }
        }
    }
    Err(last_err)
}

async fn resolve_interleaved(host: &str, port: u16) -> Result<Vec<SocketAddr>, BackendError> {
    let clean_host = host.trim_start_matches('[').trim_end_matches(']');
    if let Ok(ip) = clean_host.parse::<IpAddr>() {
        return Ok(vec![SocketAddr::new(ip, port)]);
    }
    let resolved: Vec<SocketAddr> =
        tokio::time::timeout(CONNECT_TIMEOUT, tokio::net::lookup_host((clean_host, port)))
            .await
            .map_err(|_| BackendError::Dns(format!("DNS lookup timed out for {clean_host}")))?
            .map_err(|e| BackendError::Dns(format!("DNS lookup failed for {clean_host}: {e}")))?
            .collect();
    if resolved.is_empty() {
        return Err(BackendError::Dns(format!(
            "no addresses returned for {clean_host}"
        )));
    }
    let mut v6: VecDeque<SocketAddr> = resolved.iter().copied().filter(|a| a.is_ipv6()).collect();
    let mut v4: VecDeque<SocketAddr> = resolved.iter().copied().filter(|a| a.is_ipv4()).collect();
    let mut ordered = Vec::with_capacity(resolved.len());
    while !v6.is_empty() || !v4.is_empty() {
        if let Some(a) = v6.pop_front() {
            ordered.push(a);
        }
        if let Some(a) = v4.pop_front() {
            ordered.push(a);
        }
    }
    Ok(ordered)
}

/// Happy Eyeballs v2 (RFC 8305): interleaves IPv6 and IPv4 addresses and
/// staggers connection attempts by 250 ms, returning the first connected stream.
async fn connect_happy_eyeballs(host: &str, port: u16) -> Result<TcpStream, BackendError> {
    let addrs = resolve_interleaved(host, port).await?;
    if addrs.len() == 1 {
        let stream = tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect(addrs[0]))
            .await
            .map_err(|_| BackendError::Connect("TCP connect timed out".into()))?
            .map_err(|e| BackendError::Connect(format!("TCP connect failed: {e}")))?;
        let _ = stream.set_nodelay(true);
        return Ok(stream);
    }

    let deadline = Instant::now() + CONNECT_TIMEOUT;
    let mut set = tokio::task::JoinSet::new();
    let mut idx = 0usize;
    let mut last_err = "TCP connect failed".to_owned();

    loop {
        if idx < addrs.len() {
            let addr = addrs[idx];
            idx += 1;
            set.spawn(async move { TcpStream::connect(addr).await });
        }

        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            set.abort_all();
            return Err(BackendError::Connect("TCP connect timed out".into()));
        }

        let step_wait = if idx < addrs.len() {
            HAPPY_EYEBALLS_DELAY.min(remaining)
        } else {
            remaining
        };

        match tokio::time::timeout(step_wait, set.join_next()).await {
            Ok(Some(Ok(Ok(stream)))) => {
                set.abort_all();
                let _ = stream.set_nodelay(true);
                return Ok(stream);
            }
            Ok(Some(Ok(Err(e)))) => {
                last_err = e.to_string();
                if set.is_empty() && idx >= addrs.len() {
                    return Err(BackendError::Connect(last_err));
                }
            }
            Ok(Some(Err(_))) => {
                if set.is_empty() && idx >= addrs.len() {
                    return Err(BackendError::Connect(last_err));
                }
            }
            Ok(None) => {
                if idx >= addrs.len() {
                    return Err(BackendError::Connect(last_err));
                }
            }
            Err(_) => {
                if idx >= addrs.len() {
                    set.abort_all();
                    return Err(BackendError::Connect("TCP connect timed out".into()));
                }
            }
        }
    }
}

async fn handshake_h1<S>(
    stream: S,
    receive_buffer_bytes: usize,
) -> Result<hyper::client::conn::http1::SendRequest<Empty<Bytes>>, BackendError>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (sender, conn) = hyper::client::conn::http1::Builder::new()
        .title_case_headers(true)
        .max_buf_size(h1_max_buf_size(receive_buffer_bytes))
        .handshake(TokioIo::new(stream))
        .await
        .map_err(|e| BackendError::Transport(format!("HTTP/1.1 handshake failed: {e}")))?;
    tokio::spawn(async move {
        let _ = conn.await;
    });
    Ok(sender)
}

async fn handshake_h2<S>(
    stream: S,
    conn_window_bytes: u32,
    stream_window_bytes: u32,
) -> Result<hyper::client::conn::http2::SendRequest<Empty<Bytes>>, BackendError>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (sender, conn) = hyper::client::conn::http2::Builder::new(TokioExecutor::new())
        .initial_connection_window_size(conn_window_bytes)
        .initial_stream_window_size(stream_window_bytes)
        .handshake(TokioIo::new(stream))
        .await
        .map_err(|e| BackendError::Transport(format!("HTTP/2 handshake failed: {e}")))?;
    tokio::spawn(async move {
        let _ = conn.await;
    });
    Ok(sender)
}

fn server_name_for(host: &str) -> Result<ServerName<'static>, BackendError> {
    let clean = host.trim_start_matches('[').trim_end_matches(']');
    ServerName::try_from(clean.to_owned())
        .map_err(|_| BackendError::Tls(format!("invalid TLS server name: {clean}")))
}

// ---------------------------------------------------------------------------
// HTTP / HTTPS / SOCKS5 proxy support

async fn connect_via_proxy(
    request: &BackendRequest,
    pool: &Arc<SessionPool>,
    origin: &OriginKey,
    proxy_raw: &str,
) -> Result<AcquiredConn, BackendError> {
    let proxy = Url::parse(proxy_raw)
        .map_err(|e| BackendError::Proxy(format!("invalid proxy URL: {e}")))?;
    let proxy_host = proxy
        .host_str()
        .ok_or_else(|| BackendError::Proxy("proxy URL missing host".into()))?;
    let proxy_port = proxy.port().unwrap_or(match proxy.scheme() {
        "https" => 443,
        "socks5" | "socks5h" => 1080,
        _ => 8080,
    });

    let tcp = connect_happy_eyeballs(proxy_host, proxy_port)
        .await
        .map_err(|e| BackendError::Proxy(format!("proxy connect failed: {e}")))?;

    match proxy.scheme() {
        "socks5" | "socks5h" => {
            let tunneled = socks5_handshake(
                tcp,
                &proxy,
                &origin.host,
                origin.port,
                proxy.scheme() == "socks5h",
            )
            .await?;
            let conn = if origin.scheme == "https" {
                upgrade_tls_and_handshake(tunneled, request, pool, origin, false).await?
            } else if origin.h2c {
                let (conn_win, stream_win) =
                    h2_window_sizes(request.max_buffered_bytes, request.max_concurrency, false);
                TransportConn::H2 {
                    pooled: PooledH2::new(handshake_h2(tunneled, conn_win, stream_win).await?),
                }
            } else {
                TransportConn::H1 {
                    sender: handshake_h1(tunneled, request.receive_buffer_bytes).await?,
                    proxy_http: false,
                }
            };
            Ok(AcquiredConn {
                conn,
                connections_opened: 1,
                fallback_reason: None,
            })
        }
        "http" => {
            if origin.scheme == "https" {
                let tunneled = http_connect_tunnel(tcp, &proxy, &origin.host, origin.port).await?;
                let conn =
                    upgrade_tls_and_handshake(tunneled, request, pool, origin, false).await?;
                Ok(AcquiredConn {
                    conn,
                    connections_opened: 1,
                    fallback_reason: None,
                })
            } else {
                let sender = handshake_h1(tcp, request.receive_buffer_bytes).await?;
                Ok(AcquiredConn {
                    conn: TransportConn::H1 {
                        sender,
                        proxy_http: true,
                    },
                    connections_opened: 1,
                    fallback_reason: None,
                })
            }
        }
        "https" => {
            // Restrict HTTPS proxy TLS ALPN to HTTP/1.1 because we issue
            // HTTP/1.1 CONNECT or HTTP/1.1 absolute-form requests over it.
            let tls_config = build_tls_config_with_alpn(
                request.tls_ca_pem.as_deref(),
                false,
                false,
                vec![b"http/1.1".to_vec()],
            )?;
            let server_name = server_name_for(proxy_host)?;
            let tls_stream = TlsConnector::from(tls_config)
                .connect(server_name, tcp)
                .await
                .map_err(|e| BackendError::Proxy(format!("proxy TLS failed: {e}")))?;
            if origin.scheme == "https" {
                let tunneled =
                    http_connect_tunnel(tls_stream, &proxy, &origin.host, origin.port).await?;
                let conn =
                    upgrade_tls_and_handshake(tunneled, request, pool, origin, false).await?;
                Ok(AcquiredConn {
                    conn,
                    connections_opened: 1,
                    fallback_reason: None,
                })
            } else {
                let sender = handshake_h1(tls_stream, request.receive_buffer_bytes).await?;
                Ok(AcquiredConn {
                    conn: TransportConn::H1 {
                        sender,
                        proxy_http: true,
                    },
                    connections_opened: 1,
                    fallback_reason: None,
                })
            }
        }
        other => Err(BackendError::Proxy(format!(
            "unsupported proxy scheme: {other}"
        ))),
    }
}

async fn http_connect_tunnel<S>(
    mut stream: S,
    proxy: &Url,
    target_host: &str,
    target_port: u16,
) -> Result<S, BackendError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let authority = if target_host.contains(':') && !target_host.starts_with('[') {
        format!("[{target_host}]:{target_port}")
    } else {
        format!("{target_host}:{target_port}")
    };
    let mut req = format!("CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\n");
    if !proxy.username().is_empty() || proxy.password().is_some() {
        let user = percent_encoding::percent_decode_str(proxy.username()).decode_utf8_lossy();
        let pass = proxy
            .password()
            .map(|p| percent_encoding::percent_decode_str(p).decode_utf8_lossy())
            .unwrap_or_default();
        let creds = format!("{user}:{pass}");
        req.push_str(&format!(
            "Proxy-Authorization: Basic {}\r\n",
            base64_encode(creds.as_bytes())
        ));
    }
    req.push_str("\r\n");
    stream
        .write_all(req.as_bytes())
        .await
        .map_err(|e| BackendError::Proxy(format!("proxy CONNECT write failed: {e}")))?;
    let mut reader = BufReader::new(stream);
    let mut status_line = String::new();
    reader
        .read_line(&mut status_line)
        .await
        .map_err(|e| BackendError::Proxy(format!("proxy CONNECT read failed: {e}")))?;
    let code = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(0);
    loop {
        let mut line = String::new();
        let n = reader
            .read_line(&mut line)
            .await
            .map_err(|e| BackendError::Proxy(format!("proxy CONNECT header read failed: {e}")))?;
        if n == 0 || line == "\r\n" || line == "\n" {
            break;
        }
    }
    if !(200..300).contains(&code) {
        return Err(BackendError::Proxy(format!(
            "proxy CONNECT rejected with status {code}"
        )));
    }
    Ok(reader.into_inner())
}

async fn socks5_handshake(
    mut stream: TcpStream,
    proxy: &Url,
    target_host: &str,
    target_port: u16,
    remote_dns: bool,
) -> Result<TcpStream, BackendError> {
    let has_auth = !proxy.username().is_empty() || proxy.password().is_some();
    let greeting: &[u8] = if has_auth {
        &[0x05, 0x02, 0x00, 0x02]
    } else {
        &[0x05, 0x01, 0x00]
    };
    stream
        .write_all(greeting)
        .await
        .map_err(|e| BackendError::Proxy(format!("SOCKS5 greeting failed: {e}")))?;
    let mut resp = [0u8; 2];
    stream
        .read_exact(&mut resp)
        .await
        .map_err(|e| BackendError::Proxy(format!("SOCKS5 greeting reply failed: {e}")))?;
    if resp[0] != 0x05 {
        return Err(BackendError::Proxy("invalid SOCKS5 version".into()));
    }
    if resp[1] == 0x02 {
        let user = percent_encoding::percent_decode_str(proxy.username()).decode_utf8_lossy();
        let pass = proxy
            .password()
            .map(|p| percent_encoding::percent_decode_str(p).decode_utf8_lossy())
            .unwrap_or_default();
        if user.len() > 255 || pass.len() > 255 {
            return Err(BackendError::Proxy("SOCKS5 credentials too long".into()));
        }
        let mut auth = Vec::with_capacity(3 + user.len() + pass.len());
        auth.push(0x01);
        auth.push(user.len() as u8);
        auth.extend_from_slice(user.as_bytes());
        auth.push(pass.len() as u8);
        auth.extend_from_slice(pass.as_bytes());
        stream
            .write_all(&auth)
            .await
            .map_err(|e| BackendError::Proxy(format!("SOCKS5 auth write failed: {e}")))?;
        let mut auth_resp = [0u8; 2];
        stream
            .read_exact(&mut auth_resp)
            .await
            .map_err(|e| BackendError::Proxy(format!("SOCKS5 auth reply failed: {e}")))?;
        if auth_resp[1] != 0x00 {
            return Err(BackendError::Proxy("SOCKS5 authentication failed".into()));
        }
    } else if resp[1] != 0x00 {
        return Err(BackendError::Proxy(
            "SOCKS5 no acceptable auth method".into(),
        ));
    }

    let mut req = vec![0x05, 0x01, 0x00];
    let clean_host = target_host.trim_start_matches('[').trim_end_matches(']');
    if let Ok(ip) = clean_host.parse::<IpAddr>() {
        match ip {
            IpAddr::V4(v4) => {
                req.push(0x01);
                req.extend_from_slice(&v4.octets());
            }
            IpAddr::V6(v6) => {
                req.push(0x04);
                req.extend_from_slice(&v6.octets());
            }
        }
    } else if !remote_dns {
        let addrs = resolve_interleaved(clean_host, target_port).await?;
        match addrs[0].ip() {
            IpAddr::V4(v4) => {
                req.push(0x01);
                req.extend_from_slice(&v4.octets());
            }
            IpAddr::V6(v6) => {
                req.push(0x04);
                req.extend_from_slice(&v6.octets());
            }
        }
    } else {
        if clean_host.len() > 255 {
            return Err(BackendError::Proxy("SOCKS5 target host too long".into()));
        }
        req.push(0x03);
        req.push(clean_host.len() as u8);
        req.extend_from_slice(clean_host.as_bytes());
    }
    req.extend_from_slice(&target_port.to_be_bytes());
    stream
        .write_all(&req)
        .await
        .map_err(|e| BackendError::Proxy(format!("SOCKS5 connect write failed: {e}")))?;

    let mut head = [0u8; 4];
    stream
        .read_exact(&mut head)
        .await
        .map_err(|e| BackendError::Proxy(format!("SOCKS5 connect reply failed: {e}")))?;
    if head[0] != 0x05 || head[1] != 0x00 {
        return Err(BackendError::Proxy(format!(
            "SOCKS5 connect rejected (code {})",
            head[1]
        )));
    }
    let skip_len = match head[3] {
        0x01 => 4 + 2,
        0x04 => 16 + 2,
        0x03 => {
            let mut l = [0u8; 1];
            stream
                .read_exact(&mut l)
                .await
                .map_err(|e| BackendError::Proxy(format!("SOCKS5 atyp read failed: {e}")))?;
            l[0] as usize + 2
        }
        _ => return Err(BackendError::Proxy("SOCKS5 invalid address type".into())),
    };
    let mut discard = vec![0u8; skip_len];
    stream
        .read_exact(&mut discard)
        .await
        .map_err(|e| BackendError::Proxy(format!("SOCKS5 bind addr read failed: {e}")))?;
    Ok(stream)
}

fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = chunk.get(1).copied().unwrap_or(0) as u32;
        let b2 = chunk.get(2).copied().unwrap_or(0) as u32;
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((triple >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((triple >> 6) & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(triple & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

#[cfg(test)]
mod tests {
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
