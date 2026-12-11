//! Direct connection acquisition, Happy Eyeballs v2, TLS upgrades, and
//! staggered HTTP/3-vs-TCP racing.

use super::super::{BackendError, BackendRequest};
use super::pool::{
    CONNECT_TIMEOUT, H3_ADVERTISED_STAGGER, H3_AVAILABLE_TTL, H3_BLOCKED_TTL, H3_IDLE_TIMEOUT,
    H3_RACE_LOST_TTL, H3_UNKNOWN_STAGGER, H3Hint, HAPPY_EYEBALLS_DELAY, OriginKey, PooledH2,
    PooledH3, SessionPool, h1_max_buf_size, h2_window_sizes,
};
use super::proxy::connect_via_proxy;
use super::{AcquiredConn, TransportConn};
use crate::Protocol;
use bytes::Bytes;
use http_body_util::Empty;
use hyper_util::rt::{TokioExecutor, TokioIo};
use rustls::pki_types::ServerName;
use std::collections::VecDeque;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;

// ---------------------------------------------------------------------------
// Connection acquisition, Happy Eyeballs v2, proxy dialing, and H3 race

pub(super) async fn acquire_connection(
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

pub(super) async fn upgrade_tls_and_handshake<S>(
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

pub(super) async fn resolve_interleaved(
    host: &str,
    port: u16,
) -> Result<Vec<SocketAddr>, BackendError> {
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
pub(super) async fn connect_happy_eyeballs(
    host: &str,
    port: u16,
) -> Result<TcpStream, BackendError> {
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

pub(super) async fn handshake_h1<S>(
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

pub(super) async fn handshake_h2<S>(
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

pub(super) fn server_name_for(host: &str) -> Result<ServerName<'static>, BackendError> {
    let clean = host.trim_start_matches('[').trim_end_matches(']');
    ServerName::try_from(clean.to_owned())
        .map_err(|_| BackendError::Tls(format!("invalid TLS server name: {clean}")))
}
