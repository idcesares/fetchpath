//! HTTP, HTTPS (CONNECT), and SOCKS5 proxy dialing for the pure-Rust backend.

use super::super::{BackendError, BackendRequest};
use super::connect::{
    connect_happy_eyeballs, handshake_h1, handshake_h2, resolve_interleaved, server_name_for,
    upgrade_tls_and_handshake,
};
use super::pool::{OriginKey, PooledH2, SessionPool, build_tls_config_with_alpn, h2_window_sizes};
use super::{AcquiredConn, TransportConn};
use std::net::IpAddr;
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;
use url::Url;

// ---------------------------------------------------------------------------
// HTTP / HTTPS / SOCKS5 proxy support

pub(super) async fn connect_via_proxy(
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

pub(super) fn base64_encode(input: &[u8]) -> String {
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
