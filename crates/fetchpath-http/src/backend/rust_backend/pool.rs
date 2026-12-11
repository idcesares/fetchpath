//! Connection, H2/H3/H1 pool state, TLS configuration, and shared Tokio runtime
//! for the pure-Rust HTTP backend.

use super::super::BackendError;
use crate::{ConnectionPartition, TransferError};
use bytes::Bytes;
use http_body_util::Empty;
use rustls::client::Resumption;
use rustls::crypto::aws_lc_rs;
use rustls::pki_types::CertificateDer;
use rustls::pki_types::pem::PemObject;
use rustls::{ClientConfig, RootCertStore};
use rustls_platform_verifier::Verifier;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use tokio::runtime::{Builder, Runtime};
use url::Url;

pub(super) const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
pub(super) const HAPPY_EYEBALLS_DELAY: Duration = Duration::from_millis(250);
pub(super) const H3_UNKNOWN_STAGGER: Duration = Duration::from_millis(75);
pub(super) const H3_ADVERTISED_STAGGER: Duration = Duration::from_millis(150);
pub(super) const H3_IDLE_TIMEOUT: Duration = Duration::from_secs(15);
pub(super) const H3_AVAILABLE_TTL: Duration = Duration::from_secs(600);
pub(super) const H3_BLOCKED_TTL: Duration = Duration::from_secs(300);
pub(super) const H3_RACE_LOST_TTL: Duration = Duration::from_secs(30);
pub(super) const H1_IDLE_TTL: Duration = Duration::from_secs(90);
pub(super) const MAX_IDLE_H1_PER_ORIGIN: usize = 16;
pub(super) const MAX_POOL_ORIGINS: usize = 64;
pub(super) const MAX_REDIRECT_DRAIN_BYTES: usize = 64 * 1024;
pub(super) const DECOMPRESS_CHUNK_BYTES: usize = 32 * 1024;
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
pub(super) const H2_SPEC_MIN_WINDOW_BYTES: u32 = 65_535;
const H2_MAX_MULTIPLEX_CONNECTION_WINDOW_BYTES: u32 = 16 * 1024 * 1024;
const H2_MAX_MULTIPLEX_STREAM_WINDOW_BYTES: u32 = 8 * 1024 * 1024;
const H2_MAX_INDEPENDENT_WINDOW_BYTES: u32 = 4 * 1024 * 1024;
const H1_MIN_BUF_BYTES: usize = 64 * 1024;
const H1_MAX_BUF_BYTES: usize = 256 * 1024;

pub(super) fn h2_window_sizes(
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

pub(super) fn h1_max_buf_size(receive_buffer_bytes: usize) -> usize {
    receive_buffer_bytes.clamp(H1_MIN_BUF_BYTES, H1_MAX_BUF_BYTES)
}

static RUNTIME: OnceLock<Result<Runtime, String>> = OnceLock::new();

pub(super) fn runtime() -> Result<&'static Runtime, TransferError> {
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
pub(super) struct OriginKey {
    pub(super) scheme: String,
    pub(super) host: String,
    pub(super) port: u16,
    pub(super) h2c: bool,
}

impl OriginKey {
    pub(super) fn from_url(url: &Url, h2c: bool) -> Result<Self, BackendError> {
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
pub(super) enum H3Hint {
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

pub(super) struct PooledH1 {
    pub(super) sender: hyper::client::conn::http1::SendRequest<Empty<Bytes>>,
    idle_since: Instant,
}

#[derive(Clone)]
pub(super) struct PooledH2 {
    pub(super) sender: hyper::client::conn::http2::SendRequest<Empty<Bytes>>,
    pub(super) in_flight: Arc<std::sync::atomic::AtomicUsize>,
}

impl PooledH2 {
    pub(super) fn new(sender: hyper::client::conn::http2::SendRequest<Empty<Bytes>>) -> Self {
        Self {
            sender,
            in_flight: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        }
    }
}

pub(super) struct H2Lease {
    pub(super) pooled: PooledH2,
    pool: Arc<SessionPool>,
    origin: OriginKey,
    pool_gen: u64,
    can_reuse: bool,
}

impl H2Lease {
    pub(super) fn acquire(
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
pub(super) struct PooledH3 {
    pub(super) sender: h3::client::SendRequest<h3_quinn::OpenStreams, Bytes>,
    pub(super) conn: quinn::Connection,
    pub(super) _endpoint: Arc<quinn::Endpoint>,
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
    pub(super) fn tcp_tls_config(&self) -> Result<Arc<ClientConfig>, BackendError> {
        self.tcp_tls
            .get_or_init(|| build_tls_config(None, true, false).map_err(|e| e.to_string()))
            .as_ref()
            .map(Arc::clone)
            .map_err(|e| BackendError::Tls(e.clone()))
    }

    pub(super) fn quic_tls_config(&self) -> Result<Arc<ClientConfig>, BackendError> {
        self.quic_tls
            .get_or_init(|| build_tls_config(None, true, true).map_err(|e| e.to_string()))
            .as_ref()
            .map(Arc::clone)
            .map_err(|e| BackendError::Tls(e.clone()))
    }

    pub(super) fn take_h1(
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

    pub(super) fn put_h1(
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

    pub(super) fn put_h2(&self, key: OriginKey, entry: PooledH2) {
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

    pub(super) fn put_h3(&self, key: OriginKey, entry: PooledH3) {
        if entry.conn.close_reason().is_some() {
            return;
        }
        let mut map = self.h3_shared.lock().unwrap_or_else(|e| e.into_inner());
        if map.len() >= MAX_POOL_ORIGINS && !map.contains_key(&key) {
            return;
        }
        map.insert(key, entry);
    }

    pub(super) fn h3_hint(&self, key: &OriginKey) -> Option<H3Hint> {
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

    pub(super) fn set_h3_hint(&self, key: OriginKey, hint: H3Hint) {
        let mut map = self.h3_hints.lock().unwrap_or_else(|e| e.into_inner());
        if map.len() >= MAX_POOL_ORIGINS && !map.contains_key(&key) {
            return;
        }
        map.insert(key, hint);
    }
}

pub(super) struct SessionPool {
    partition: Option<Arc<ConnectionPartition>>,
    pub(super) tainted: AtomicBool,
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
    pub(super) fn new(partition: Option<Arc<ConnectionPartition>>) -> Self {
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

    pub(super) fn connect_lock(&self, key: &OriginKey) -> Arc<tokio::sync::Mutex<()>> {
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

    pub(super) fn current_gen(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    pub(super) fn is_multiplex(&self) -> bool {
        self.multiplex.load(Ordering::Acquire)
    }

    pub(super) fn set_multiplex(&self, enabled: bool) {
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

    pub(super) fn taint(&self) {
        self.tainted.store(true, Ordering::Release);
    }

    pub(super) fn reset(&self) {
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

    pub(super) fn flush_to_partition(&self) {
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

    pub(super) fn tcp_tls_config(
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

    pub(super) fn quic_tls_config(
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

    pub(super) fn h3_hint(&self, key: &OriginKey) -> Option<H3Hint> {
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

    pub(super) fn set_h3_hint(&self, key: OriginKey, hint: H3Hint) {
        self.local_h3_hints
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(key.clone(), hint);
        if let Some(shared) = self.shared_pool() {
            shared.set_h3_hint(key, hint);
        }
    }

    pub(super) fn take_h1(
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

    pub(super) fn put_h1(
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

    pub(super) fn get_h2_shared(&self, key: &OriginKey) -> Option<PooledH2> {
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

    pub(super) fn put_h2_shared(&self, pool_gen: u64, key: OriginKey, entry: PooledH2) {
        if self.current_gen() != pool_gen || entry.sender.is_closed() {
            return;
        }
        self.local_h2_shared
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(key, entry);
    }

    pub(super) fn take_h2_independent(&self, key: &OriginKey) -> Option<PooledH2> {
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

    pub(super) fn put_h2_independent(&self, pool_gen: u64, key: OriginKey, entry: PooledH2) {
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

    pub(super) fn get_h3_shared(&self, key: &OriginKey) -> Option<PooledH3> {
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

    pub(super) fn put_h3_shared(&self, pool_gen: u64, key: OriginKey, entry: PooledH3) {
        if self.current_gen() != pool_gen || entry.conn.close_reason().is_some() {
            return;
        }
        self.local_h3_shared
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(key, entry);
    }
}

pub(super) fn build_tls_config(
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

pub(super) fn build_tls_config_with_alpn(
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
