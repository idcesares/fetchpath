//! Internal `HttpBackend` transport seam decoupling the scheduler, validator,
//! and redirect logic from any specific HTTP implementation (FP-152).
//!
//! Two backends implement [`HttpBackendSession`]:
//! - [`HttpBackendKind::Libcurl`]: existing libcurl `Multi`/`Easy2` transport.
//! - [`HttpBackendKind::PureRust`]: pure-Rust Tokio transport built on `hyper`,
//!   `h2`, `quinn`/`h3`, and `rustls` with the platform certificate verifier,
//!   Happy Eyeballs v2 TCP connect, and opportunistic HTTP/3 with prompt
//!   blocked-UDP fallback.

pub(crate) mod cookies;
pub(crate) mod curl_backend;
pub(crate) mod rust_backend;

use crate::{ConnectionPartition, ProtocolCapabilities, ProtocolDecision, TransferError};
use std::fmt;
use std::sync::Arc;
use std::time::Duration;
use url::Url;

/// Selectable HTTP transport backend implementation.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum HttpBackendKind {
    /// Packaged static libcurl backend (HTTP/1.1 + HTTP/2).
    Libcurl,
    /// Pure-Rust async Tokio backend (`hyper` + `h2` + `quinn`/`h3` + `rustls`
    /// with OS platform certificate verifier; HTTP/1.1 + HTTP/2 + opportunistic
    /// HTTP/3 over QUIC with prompt blocked-UDP fallback).
    #[default]
    PureRust,
}

impl HttpBackendKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Libcurl => "libcurl",
            Self::PureRust => "pure-rust",
        }
    }

    /// Resolves an explicit backend override, falling back to the
    /// `FETCHPATH_HTTP_BACKEND` environment variable (`rust` / `curl`) and
    /// finally the compiled default.
    pub fn resolve(explicit: Option<Self>) -> Self {
        if let Some(kind) = explicit {
            return kind;
        }
        match std::env::var("FETCHPATH_HTTP_BACKEND")
            .ok()
            .as_deref()
            .map(str::trim)
        {
            Some(v) if v.eq_ignore_ascii_case("curl") || v.eq_ignore_ascii_case("libcurl") => {
                Self::Libcurl
            }
            Some(v)
                if v.eq_ignore_ascii_case("rust")
                    || v.eq_ignore_ascii_case("pure-rust")
                    || v.eq_ignore_ascii_case("pure_rust") =>
            {
                Self::PureRust
            }
            _ => Self::default(),
        }
    }

    /// Reports the actual protocol capabilities supported by this backend.
    pub fn capabilities(self) -> ProtocolCapabilities {
        match self {
            Self::Libcurl => {
                let version = curl::Version::get();
                ProtocolCapabilities {
                    http2: version.feature_http2(),
                    http3: version.feature_http3(),
                }
            }
            Self::PureRust => ProtocolCapabilities {
                http2: true,
                http3: true,
            },
        }
    }
}

/// Callback interface implemented by scheduler lanes so both `Libcurl` and
/// `PureRust` backends drive the exact same response classification, clipping,
/// validation, and sink logic without touching transport internals.
pub(crate) trait BackendLaneHandler {
    fn on_header(&mut self, line: &[u8]) -> bool;
    fn on_write(&mut self, data: &[u8]) -> usize;
    fn on_progress(&mut self) -> bool;
}

/// Transport-neutral specification for one HTTP(S) request hop.
#[derive(Clone)]
pub(crate) struct BackendRequest {
    pub url: Url,
    pub range: Option<String>,
    pub if_range: Option<String>,
    pub allow_compression: bool,
    pub user_agent: Option<String>,
    pub referer: Option<String>,
    pub cookie_lines: Vec<String>,
    pub custom_headers: Vec<(String, String)>,
    pub proxy: Option<String>,
    pub tls_ca_pem: Option<Vec<u8>>,
    pub http2_prior_knowledge: bool,
    pub receive_buffer_bytes: usize,
    pub max_buffered_bytes: usize,
    pub max_concurrency: usize,
    pub fresh_connect: bool,
    pub forbid_reuse: bool,
    pub pipewait: bool,
    pub decision: ProtocolDecision,
}

/// Transport-neutral error classification for a finished lane.
#[derive(Clone, Debug)]
pub(crate) enum BackendError {
    /// The `on_write` callback returned fewer bytes than offered (clipped,
    /// retired, verdict-rejected, or sink error).
    WriteAborted,
    /// Connection refused, unreachable, or aborted before response.
    Connect(String),
    /// DNS resolution failure.
    Dns(String),
    /// Proxy resolution or tunnel failure.
    Proxy(String),
    /// TLS handshake or certificate verification failure.
    Tls(String),
    /// Server returned HTTP error status `>= 400`.
    HttpStatus { status: u32, detail: String },
    /// Other transport failure (mid-stream reset, timeout, malformed wire data).
    Transport(String),
}

impl BackendError {
    pub(crate) fn is_write_error(&self) -> bool {
        matches!(self, Self::WriteAborted)
    }

    /// Errors on the very first request where immediate retry will only repeat
    /// the same fatal failure (matching libcurl's open-phase checks).
    pub(crate) fn is_fatal_open(&self) -> bool {
        matches!(
            self,
            Self::Connect(_) | Self::Dns(_) | Self::Proxy(_) | Self::Tls(_)
        )
    }
}

impl fmt::Display for BackendError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::WriteAborted => f.write_str("transfer write aborted"),
            Self::Connect(detail)
            | Self::Dns(detail)
            | Self::Proxy(detail)
            | Self::Tls(detail)
            | Self::Transport(detail) => f.write_str(detail),
            Self::HttpStatus { status, detail } => {
                if detail.is_empty() {
                    write!(f, "HTTP status {status}")
                } else {
                    f.write_str(detail)
                }
            }
        }
    }
}

/// Completion notification for one active lane.
pub(crate) struct LaneCompletion {
    pub id: usize,
    pub result: Result<(), BackendError>,
}

/// Metadata recovered when detaching a lane from the backend session.
pub(crate) struct DetachedLane<H> {
    pub handler: H,
    pub connections_opened: u32,
    pub status_code: Option<u32>,
    pub response_cookies: Vec<String>,
    pub fallback_reason: Option<&'static str>,
}

/// Internal transport seam implemented by each HTTP backend.
pub(crate) trait HttpBackendSession<H: BackendLaneHandler> {
    fn add_lane(
        &mut self,
        id: usize,
        request: BackendRequest,
        handler: H,
    ) -> Result<(), TransferError>;

    fn get_lane(&self, id: usize) -> Option<&H>;

    fn remove_lane(&mut self, id: usize) -> Result<DetachedLane<H>, TransferError>;

    fn perform(&mut self) -> Result<Vec<LaneCompletion>, TransferError>;

    fn wait(&mut self, timeout: Duration) -> Result<(), TransferError>;

    fn set_multiplexing(&mut self, enabled: bool) -> Result<(), TransferError>;

    fn reset_pool(&mut self) -> Result<(), TransferError>;

    fn taint_pool(&mut self);
}

/// Concrete dispatch wrapper over the supported [`HttpBackendSession`]
/// implementations so the scheduler stays backend-agnostic without boxing every
/// callback.
pub(crate) enum ActiveSession<H: BackendLaneHandler> {
    Curl(curl_backend::CurlSession<H>),
    Rust(rust_backend::RustSession<H>),
}

impl<H: BackendLaneHandler> ActiveSession<H> {
    pub(crate) fn open(
        kind: HttpBackendKind,
        pool: Option<Arc<ConnectionPartition>>,
    ) -> Result<Self, TransferError> {
        match kind {
            HttpBackendKind::Libcurl => Ok(Self::Curl(curl_backend::CurlSession::open(pool)?)),
            HttpBackendKind::PureRust => Ok(Self::Rust(rust_backend::RustSession::open(pool)?)),
        }
    }
}

impl<H: BackendLaneHandler> HttpBackendSession<H> for ActiveSession<H> {
    fn add_lane(
        &mut self,
        id: usize,
        request: BackendRequest,
        handler: H,
    ) -> Result<(), TransferError> {
        match self {
            Self::Curl(s) => s.add_lane(id, request, handler),
            Self::Rust(s) => s.add_lane(id, request, handler),
        }
    }

    fn get_lane(&self, id: usize) -> Option<&H> {
        match self {
            Self::Curl(s) => s.get_lane(id),
            Self::Rust(s) => s.get_lane(id),
        }
    }

    fn remove_lane(&mut self, id: usize) -> Result<DetachedLane<H>, TransferError> {
        match self {
            Self::Curl(s) => s.remove_lane(id),
            Self::Rust(s) => s.remove_lane(id),
        }
    }

    fn perform(&mut self) -> Result<Vec<LaneCompletion>, TransferError> {
        match self {
            Self::Curl(s) => s.perform(),
            Self::Rust(s) => s.perform(),
        }
    }

    fn wait(&mut self, timeout: Duration) -> Result<(), TransferError> {
        match self {
            Self::Curl(s) => s.wait(timeout),
            Self::Rust(s) => s.wait(timeout),
        }
    }

    fn set_multiplexing(&mut self, enabled: bool) -> Result<(), TransferError> {
        match self {
            Self::Curl(s) => s.set_multiplexing(enabled),
            Self::Rust(s) => s.set_multiplexing(enabled),
        }
    }

    fn reset_pool(&mut self) -> Result<(), TransferError> {
        match self {
            Self::Curl(s) => s.reset_pool(),
            Self::Rust(s) => s.reset_pool(),
        }
    }

    fn taint_pool(&mut self) {
        match self {
            Self::Curl(s) => s.taint_pool(),
            Self::Rust(s) => s.taint_pool(),
        }
    }
}
