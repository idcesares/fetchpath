use std::{fs, io, path::PathBuf, time::Duration};

use fetchpath_http::{
    Authentication, CompatibilityContext, CredentialSecret, TransferError, transfer_compatibility,
};
use serde_json::Value;

fn fixture() -> Value {
    let path = std::env::var("FETCHPATH_COMPATIBILITY_FIXTURE")
        .expect("run through tests/compatibility/run.ps1");
    serde_json::from_slice(&fs::read(path).expect("read fixture state"))
        .expect("parse fixture state")
}

fn value(state: &Value, key: &str) -> String {
    state[key].as_str().expect("fixture string").to_owned()
}

fn password_context(state: &Value) -> CompatibilityContext {
    CompatibilityContext {
        authentication: Some(Authentication::Password {
            username: value(state, "username"),
            password: CredentialSecret::new(value(state, "password")),
        }),
        timeout: Some(Duration::from_secs(5)),
        ..CompatibilityContext::default()
    }
}

fn download(
    url: &str,
    context: &CompatibilityContext,
    expected: &[u8],
    start: usize,
) -> Result<Vec<u8>, TransferError> {
    let mut output = expected[..start].to_vec();
    let report = transfer_compatibility(
        url,
        context,
        start as u64,
        || false,
        |chunk| {
            if chunk.offset != output.len() as u64 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "non-sequential offset",
                ));
            }
            output.extend_from_slice(chunk.bytes);
            Ok(())
        },
    )?;
    assert_eq!(report.resumed_from, start as u64);
    assert_eq!(report.transferred_bytes, (expected.len() - start) as u64);
    assert_eq!(report.total_bytes, expected.len() as u64);
    Ok(output)
}

#[test]
#[ignore = "requires real protocol fixtures; run tests/compatibility/run.ps1"]
fn ftp_auth_unicode_path_and_resume_are_real() {
    let state = fixture();
    let expected = fs::read(value(&state, "payload_path")).unwrap();
    let context = password_context(&state);
    let url = value(&state, "ftp_url");

    assert_eq!(download(&url, &context, &expected, 0).unwrap(), expected);
    assert_eq!(
        download(&url, &context, &expected, 65_537).unwrap(),
        expected
    );

    let wrong = CompatibilityContext {
        authentication: Some(Authentication::Password {
            username: value(&state, "username"),
            password: CredentialSecret::new("not-the-password"),
        }),
        ..context
    };
    let error = download(&url, &wrong, &expected, 0).unwrap_err();
    assert!(matches!(error, TransferError::Authentication(_)));
    assert!(!error.to_string().contains("not-the-password"));
}

#[test]
#[ignore = "requires real protocol fixtures; run tests/compatibility/run.ps1"]
fn ftps_requires_a_trusted_certificate_and_resumes() {
    let state = fixture();
    let expected = fs::read(value(&state, "payload_path")).unwrap();
    let url = value(&state, "ftps_url");
    let untrusted = password_context(&state);
    let error = download(&url, &untrusted, &expected, 0).unwrap_err();
    assert!(matches!(error, TransferError::Certificate(_)));

    let mut trusted = untrusted;
    trusted.tls_ca_pem = Some(fs::read(value(&state, "ca_path")).unwrap());
    assert_eq!(download(&url, &trusted, &expected, 0).unwrap(), expected);
    assert_eq!(
        download(&url, &trusted, &expected, 65_537).unwrap(),
        expected
    );
}

#[test]
#[ignore = "requires real protocol fixtures; run tests/compatibility/run.ps1"]
fn sftp_checks_host_key_supports_both_auth_modes_and_resumes() {
    let state = fixture();
    let expected = fs::read(value(&state, "payload_path")).unwrap();
    let url = value(&state, "sftp_url");
    let mut password = password_context(&state);
    password.ssh_known_hosts = Some(PathBuf::from(value(&state, "known_hosts")));
    assert_eq!(download(&url, &password, &expected, 0).unwrap(), expected);
    assert_eq!(
        download(&url, &password, &expected, 65_537).unwrap(),
        expected
    );

    let wrong_password = CompatibilityContext {
        authentication: Some(Authentication::Password {
            username: value(&state, "username"),
            password: CredentialSecret::new("not-the-password"),
        }),
        ..password.clone()
    };
    let error = download(&url, &wrong_password, &expected, 0).unwrap_err();
    assert!(matches!(error, TransferError::Authentication(_)));
    assert!(!error.to_string().contains("not-the-password"));

    let key = CompatibilityContext {
        authentication: Some(Authentication::SshKey {
            username: value(&state, "username"),
            private_key: PathBuf::from(value(&state, "private_key")),
            passphrase: None,
        }),
        ..password.clone()
    };
    assert_eq!(download(&url, &key, &expected, 0).unwrap(), expected);

    let rsa_key = CompatibilityContext {
        authentication: Some(Authentication::SshKey {
            username: value(&state, "username"),
            private_key: PathBuf::from(value(&state, "rsa_private_key")),
            passphrase: None,
        }),
        ..password.clone()
    };
    let error = download(&url, &rsa_key, &expected, 0).unwrap_err();
    assert!(matches!(error, TransferError::Authentication(ref detail)
        if detail.contains("RSA private keys are disabled")));

    let wrong_host = CompatibilityContext {
        ssh_known_hosts: Some(PathBuf::from(value(&state, "wrong_known_hosts"))),
        ..password
    };
    let error = download(&url, &wrong_host, &expected, 0).unwrap_err();
    assert!(matches!(error, TransferError::HostKey(_)));
}

// ---------------------------------------------------------------------------
// FP-152: Controlled HTTPS H1 / H2 / H3 (QUIC), blocked-UDP fallback, strict
// TLS verification, and cross-origin redirect secret-stripping tests (A06/A07).

mod http_matrix {
    use bytes::Bytes;
    use fetchpath_http::{
        GlobalBudget, HttpBackendKind, Protocol, RequestContext, SegmentMonitor, TransferError,
        TransferLimits, transfer_resumable,
    };
    use http::{HeaderValue, Request, Response, StatusCode};
    use http_body_util::Full;
    use hyper::service::service_fn;
    use hyper_util::rt::{TokioExecutor, TokioIo};
    use rcgen::{
        BasicConstraints, CertificateParams, DistinguishedName, IsCa, Issuer, KeyPair, SanType,
    };
    use rustls::ServerConfig;
    use rustls::crypto::aws_lc_rs;
    use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
    use std::net::SocketAddr;
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};
    use tokio::net::{TcpListener, UdpSocket};
    use tokio::runtime::Runtime;
    use tokio_rustls::TlsAcceptor;

    struct TestPki {
        ca_pem: Vec<u8>,
        cert_chain: Vec<CertificateDer<'static>>,
        key_der: PrivateKeyDer<'static>,
    }

    fn generate_pki() -> TestPki {
        let mut ca_params = CertificateParams::default();
        ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        let mut dn = DistinguishedName::new();
        dn.push(rcgen::DnType::CommonName, "Fetchpath Test CA");
        ca_params.distinguished_name = dn;
        let ca_key = KeyPair::generate().unwrap();
        let ca_cert = ca_params.self_signed(&ca_key).unwrap();
        let issuer = Issuer::from_params(&ca_params, &ca_key);

        let mut leaf_params = CertificateParams::new(vec!["localhost".to_owned()]).unwrap();
        leaf_params
            .subject_alt_names
            .push(SanType::IpAddress(std::net::IpAddr::V4(
                std::net::Ipv4Addr::LOCALHOST,
            )));
        let leaf_key = KeyPair::generate().unwrap();
        let leaf_cert = leaf_params.signed_by(&leaf_key, &issuer).unwrap();

        TestPki {
            ca_pem: ca_cert.pem().into_bytes(),
            cert_chain: vec![leaf_cert.der().clone(), ca_cert.der().clone()],
            key_der: PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(leaf_key.serialize_der())),
        }
    }

    fn parse_range(raw: Option<&str>, total: usize) -> Option<(usize, usize)> {
        let raw = raw?.strip_prefix("bytes=")?;
        let (s, e) = raw.split_once('-')?;
        let start: usize = s.parse().ok()?;
        let end: usize = if e.is_empty() {
            total.checked_sub(1)?
        } else {
            e.parse::<usize>().ok()?.min(total.checked_sub(1)?)
        };
        (start <= end && end < total).then_some((start, end))
    }

    fn make_response(
        body: &Bytes,
        range_hdr: Option<&str>,
    ) -> (StatusCode, Vec<(&'static str, String)>, Bytes) {
        let total = body.len();
        if let Some((start, end)) = parse_range(range_hdr, total) {
            let slice = body.slice(start..=end);
            (
                StatusCode::PARTIAL_CONTENT,
                vec![
                    ("etag", "\"fp152-fixture\"".into()),
                    ("content-length", slice.len().to_string()),
                    ("content-range", format!("bytes {start}-{end}/{total}")),
                ],
                slice,
            )
        } else {
            (
                StatusCode::OK,
                vec![
                    ("etag", "\"fp152-fixture\"".into()),
                    ("content-length", total.to_string()),
                ],
                body.clone(),
            )
        }
    }

    type RequestHook = Arc<dyn Fn(&http::HeaderMap) -> Option<String> + Send + Sync>;

    fn spawn_https_tcp_server(
        rt: &Runtime,
        pki: &TestPki,
        alpn: Vec<Vec<u8>>,
        body: Bytes,
        on_req: Option<RequestHook>,
    ) -> (SocketAddr, tokio::task::JoinHandle<()>) {
        let mut cfg = ServerConfig::builder_with_provider(Arc::new(aws_lc_rs::default_provider()))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(pki.cert_chain.clone(), pki.key_der.clone_key())
            .unwrap();
        cfg.alpn_protocols = alpn;
        let acceptor = TlsAcceptor::from(Arc::new(cfg));

        let listener = rt
            .block_on(TcpListener::bind("127.0.0.1:0"))
            .expect("bind tcp");
        let addr = listener.local_addr().unwrap();
        let handle = rt.spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let acceptor = acceptor.clone();
                let body = body.clone();
                let on_req = on_req.clone();
                tokio::spawn(async move {
                    let Ok(tls) = acceptor.accept(stream).await else {
                        return;
                    };
                    let is_h2 = tls.get_ref().1.alpn_protocol() == Some(b"h2".as_slice());
                    let io = TokioIo::new(tls);
                    let svc = service_fn(move |req: Request<hyper::body::Incoming>| {
                        let body = body.clone();
                        let on_req = on_req.clone();
                        async move {
                            if let Some(cb) = &on_req
                                && let Some(location) = cb(req.headers())
                            {
                                let resp = Response::builder()
                                    .status(StatusCode::FOUND)
                                    .header("location", location)
                                    .header("content-length", "0")
                                    .body(Full::new(Bytes::new()))
                                    .unwrap();
                                return Ok::<_, hyper::Error>(resp);
                            }
                            let range_hdr = req
                                .headers()
                                .get(http::header::RANGE)
                                .and_then(|v| v.to_str().ok());
                            let (status, hdrs, payload) = make_response(&body, range_hdr);
                            let mut builder = Response::builder().status(status);
                            for (k, v) in hdrs {
                                builder = builder.header(k, v);
                            }
                            Ok::<_, hyper::Error>(builder.body(Full::new(payload)).unwrap())
                        }
                    });
                    if is_h2 {
                        let _ = hyper::server::conn::http2::Builder::new(TokioExecutor::new())
                            .serve_connection(io, svc)
                            .await;
                    } else {
                        let _ = hyper::server::conn::http1::Builder::new()
                            .serve_connection(io, svc)
                            .await;
                    }
                });
            }
        });
        (addr, handle)
    }

    fn spawn_h3_server(
        rt: &Runtime,
        pki: &TestPki,
        body: Bytes,
        on_req: Option<RequestHook>,
    ) -> (SocketAddr, tokio::task::JoinHandle<()>) {
        let mut tls = ServerConfig::builder_with_provider(Arc::new(aws_lc_rs::default_provider()))
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(pki.cert_chain.clone(), pki.key_der.clone_key())
            .unwrap();
        tls.alpn_protocols = vec![b"h3".to_vec()];
        let quic_srv = quinn::crypto::rustls::QuicServerConfig::try_from(tls).unwrap();
        let server_cfg = quinn::ServerConfig::with_crypto(Arc::new(quic_srv));

        let (endpoint, addr) = rt.block_on(async {
            let ep = quinn::Endpoint::server(server_cfg, "127.0.0.1:0".parse().unwrap()).unwrap();
            let addr = ep.local_addr().unwrap();
            (ep, addr)
        });

        let handle = rt.spawn(async move {
            while let Some(incoming) = endpoint.accept().await {
                let body = body.clone();
                let on_req = on_req.clone();
                tokio::spawn(async move {
                    let Ok(conn) = incoming.await else {
                        return;
                    };
                    let Ok(mut h3_conn) =
                        h3::server::Connection::new(h3_quinn::Connection::new(conn)).await
                    else {
                        return;
                    };
                    while let Ok(Some(resolver)) = h3_conn.accept().await {
                        let body = body.clone();
                        let on_req = on_req.clone();
                        tokio::spawn(async move {
                            let Ok((req, mut stream)) = resolver.resolve_request().await else {
                                return;
                            };
                            if let Some(cb) = &on_req
                                && let Some(location) = cb(req.headers())
                            {
                                let resp = Response::builder()
                                    .status(StatusCode::FOUND)
                                    .header("location", location)
                                    .header("content-length", "0")
                                    .body(())
                                    .unwrap();
                                let _ = stream.send_response(resp).await;
                                let _ = stream.finish().await;
                                return;
                            }
                            let range_hdr = req
                                .headers()
                                .get(http::header::RANGE)
                                .and_then(|v| v.to_str().ok());
                            let (status, hdrs, payload) = make_response(&body, range_hdr);
                            let mut builder = Response::builder().status(status);
                            for (k, v) in hdrs {
                                builder = builder.header(k, HeaderValue::from_str(&v).unwrap());
                            }
                            let resp = builder.body(()).unwrap();
                            if stream.send_response(resp).await.is_err() {
                                return;
                            }
                            for chunk in payload.chunks(64 * 1024) {
                                if stream
                                    .send_data(Bytes::copy_from_slice(chunk))
                                    .await
                                    .is_err()
                                {
                                    return;
                                }
                            }
                            let _ = stream.finish().await;
                        });
                    }
                });
            }
        });
        (addr, handle)
    }

    fn fetch_all(
        url: &str,
        context: &RequestContext,
        expected_len: usize,
    ) -> Result<(Vec<u8>, fetchpath_http::TransferReport), TransferError> {
        let mut out = vec![0u8; expected_len];
        let budget = GlobalBudget::new(8, 16 * 1024 * 1024).unwrap();
        let limits = TransferLimits {
            max_concurrency: 4,
            min_segment_bytes: 256 * 1024,
            min_adaptive_bytes: 512 * 1024,
            ..TransferLimits::default()
        };
        let report = transfer_resumable(
            url,
            context,
            limits,
            &budget,
            &SegmentMonitor::default(),
            None,
            || false,
            |chunk| {
                let start = chunk.offset as usize;
                let end = start + chunk.bytes.len();
                out[start..end].copy_from_slice(chunk.bytes);
                Ok(())
            },
        )?;
        Ok((out, report))
    }

    #[test]
    fn controlled_https_h1_h2_and_h3_negotiate_honestly_and_verify_bytes() {
        let rt = Runtime::new().unwrap();
        let pki = generate_pki();
        let payload = Bytes::from(
            (0..(1024 * 1024))
                .map(|i| ((i * 31) ^ (i >> 5)) as u8)
                .collect::<Vec<_>>(),
        );

        let (h1_addr, h1_task) =
            spawn_https_tcp_server(&rt, &pki, vec![b"http/1.1".to_vec()], payload.clone(), None);
        let (h2_addr, h2_task) = spawn_https_tcp_server(
            &rt,
            &pki,
            vec![b"h2".to_vec(), b"http/1.1".to_vec()],
            payload.clone(),
            None,
        );
        let (h3_addr, h3_task) = spawn_h3_server(&rt, &pki, payload.clone(), None);

        let ctx = RequestContext {
            backend: Some(HttpBackendKind::PureRust),
            tls_ca_pem: Some(pki.ca_pem.clone()),
            ..RequestContext::default()
        };

        // 1. Controlled HTTPS HTTP/1.1
        let (got_h1, rep_h1) = fetch_all(
            &format!("https://127.0.0.1:{}/file", h1_addr.port()),
            &ctx,
            payload.len(),
        )
        .unwrap();
        assert_eq!(got_h1, payload.as_ref());
        assert_eq!(rep_h1.negotiated_protocol, Protocol::Http1);
        assert!(
            rep_h1
                .fallback_reasons
                .contains(&"negotiated_lower_protocol")
        );

        // 2. Controlled HTTPS HTTP/2
        let (got_h2, rep_h2) = fetch_all(
            &format!("https://127.0.0.1:{}/file", h2_addr.port()),
            &ctx,
            payload.len(),
        )
        .unwrap();
        assert_eq!(got_h2, payload.as_ref());
        assert_eq!(rep_h2.negotiated_protocol, Protocol::Http2);
        assert!(rep_h2.used_ranges);

        // 3. Controlled HTTP/3 over QUIC
        let (got_h3, rep_h3) = fetch_all(
            &format!("https://127.0.0.1:{}/file", h3_addr.port()),
            &ctx,
            payload.len(),
        )
        .unwrap();
        assert_eq!(got_h3, payload.as_ref());
        assert_eq!(rep_h3.preferred_protocol, Protocol::Http3);
        assert_eq!(rep_h3.negotiated_protocol, Protocol::Http3);
        assert!(
            rep_h3.fallback_reasons.is_empty(),
            "native H3 should report zero fallbacks: {:?}",
            rep_h3.fallback_reasons
        );
        assert!(rep_h3.used_ranges);

        h1_task.abort();
        h2_task.abort();
        h3_task.abort();
    }

    #[test]
    fn blocked_udp_falls_back_promptly_from_h3_to_h2_with_honest_reason() {
        let rt = Runtime::new().unwrap();
        let pki = generate_pki();
        let payload = Bytes::from(vec![0x5a_u8; 768 * 1024]);

        let (tcp_addr, tcp_task) = spawn_https_tcp_server(
            &rt,
            &pki,
            vec![b"h2".to_vec(), b"http/1.1".to_vec()],
            payload.clone(),
            None,
        );
        // Bind a UDP blackhole on the EXACT same port as the HTTPS TCP server:
        // silently consumes and drops every QUIC Initial packet, simulating a
        // firewall that blackholes UDP/443.
        let udp_task = rt.spawn(async move {
            let sock = UdpSocket::bind(tcp_addr).await.unwrap();
            let mut buf = [0u8; 2048];
            while sock.recv_from(&mut buf).await.is_ok() {}
        });

        let ctx = RequestContext {
            backend: Some(HttpBackendKind::PureRust),
            tls_ca_pem: Some(pki.ca_pem.clone()),
            ..RequestContext::default()
        };
        let started = Instant::now();
        let (got, report) = fetch_all(
            &format!("https://127.0.0.1:{}/file", tcp_addr.port()),
            &ctx,
            payload.len(),
        )
        .unwrap();
        let elapsed = started.elapsed();

        assert_eq!(got, payload.as_ref());
        assert_eq!(report.preferred_protocol, Protocol::Http3);
        assert_eq!(report.negotiated_protocol, Protocol::Http2);
        assert!(
            report
                .fallback_reasons
                .contains(&"http3_race_fallback_to_tcp")
                || report
                    .fallback_reasons
                    .contains(&"http3_udp_blocked_fallback"),
            "expected blocked-UDP / race fallback reason, got {:?}",
            report.fallback_reasons
        );
        assert!(
            elapsed < Duration::from_secs(2),
            "blocked-UDP fallback must be prompt (< 2 s), took {elapsed:?}"
        );

        tcp_task.abort();
        udp_task.abort();
    }

    #[test]
    fn untrusted_tls_certificate_fails_closed_on_h2_and_h3() {
        let rt = Runtime::new().unwrap();
        let server_pki = generate_pki();
        let wrong_ca = generate_pki();
        let payload = Bytes::from_static(b"secret-body");

        let (h2_addr, h2_task) = spawn_https_tcp_server(
            &rt,
            &server_pki,
            vec![b"h2".to_vec()],
            payload.clone(),
            None,
        );
        let (h3_addr, h3_task) = spawn_h3_server(&rt, &server_pki, payload.clone(), None);

        // Platform verifier must reject the self-signed test CA.
        let platform_ctx = RequestContext {
            backend: Some(HttpBackendKind::PureRust),
            ..RequestContext::default()
        };
        let err_h2 = fetch_all(
            &format!("https://127.0.0.1:{}/file", h2_addr.port()),
            &platform_ctx,
            payload.len(),
        )
        .unwrap_err();
        assert!(
            matches!(err_h2, TransferError::Certificate(_)),
            "expected Certificate error on untrusted H2 cert, got {err_h2:?}"
        );

        // Wrong explicit CA must also fail closed on QUIC/H3.
        let wrong_ca_ctx = RequestContext {
            backend: Some(HttpBackendKind::PureRust),
            tls_ca_pem: Some(wrong_ca.ca_pem.clone()),
            ..RequestContext::default()
        };
        let err_h3 = fetch_all(
            &format!("https://127.0.0.1:{}/file", h3_addr.port()),
            &wrong_ca_ctx,
            payload.len(),
        )
        .unwrap_err();
        assert!(
            matches!(err_h3, TransferError::Certificate(_)),
            "expected Certificate error on untrusted H3 cert, got {err_h3:?}"
        );

        h2_task.abort();
        h3_task.abort();
    }

    #[test]
    fn cross_origin_https_redirect_strips_secrets_on_pure_rust_backend() {
        let rt = Runtime::new().unwrap();
        let pki = generate_pki();
        let payload = Bytes::from(vec![0x3c_u8; 64 * 1024]);

        let seen_origin2 = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
        let seen_origin2_cb = Arc::clone(&seen_origin2);
        let (origin2_addr, origin2_task) = spawn_https_tcp_server(
            &rt,
            &pki,
            vec![b"h2".to_vec(), b"http/1.1".to_vec()],
            payload.clone(),
            Some(Arc::new(move |headers| {
                let mut guard = seen_origin2_cb.lock().unwrap();
                for (k, v) in headers {
                    if let Ok(s) = v.to_str() {
                        guard.push((k.as_str().to_ascii_lowercase(), s.to_owned()));
                    }
                }
                None
            })),
        );

        let seen_origin1 = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
        let seen_origin1_cb = Arc::clone(&seen_origin1);
        let target_url = format!("https://127.0.0.1:{}/final", origin2_addr.port());
        let (origin1_addr, origin1_task) = spawn_h3_server(
            &rt,
            &pki,
            Bytes::new(),
            Some(Arc::new(move |headers| {
                let mut guard = seen_origin1_cb.lock().unwrap();
                for (k, v) in headers {
                    if let Ok(s) = v.to_str() {
                        guard.push((k.as_str().to_ascii_lowercase(), s.to_owned()));
                    }
                }
                Some(target_url.clone())
            })),
        );

        let ctx = RequestContext {
            backend: Some(HttpBackendKind::PureRust),
            tls_ca_pem: Some(pki.ca_pem.clone()),
            user_agent: Some("Fetchpath-Test/2.0".into()),
            referer: Some("https://origin1.private/secret".into()),
            cookie_lines: vec!["127.0.0.1\tFALSE\t/\tTRUE\t0\tsession\ttop-secret-cookie".into()],
            custom_headers: vec![("Authorization".into(), "Bearer super-secret-token".into())],
            ..RequestContext::default()
        };

        let (got, _report) = fetch_all(
            &format!("https://127.0.0.1:{}/start", origin1_addr.port()),
            &ctx,
            payload.len(),
        )
        .unwrap();
        assert_eq!(got, payload.as_ref());

        let h1 = seen_origin1.lock().unwrap();
        assert!(
            h1.iter()
                .any(|(k, v)| k == "cookie" && v.contains("top-secret-cookie"))
        );
        assert!(
            h1.iter()
                .any(|(k, v)| k == "authorization" && v.contains("super-secret-token"))
        );
        assert!(
            h1.iter()
                .any(|(k, v)| k == "referer" && v.contains("origin1.private"))
        );

        let h2 = seen_origin2.lock().unwrap();
        assert!(
            !h2.iter().any(|(k, _)| k == "cookie"),
            "cookie leaked: {h2:?}"
        );
        assert!(
            !h2.iter().any(|(k, _)| k == "authorization"),
            "authorization leaked: {h2:?}"
        );
        assert!(
            !h2.iter().any(|(k, _)| k == "referer"),
            "referer leaked: {h2:?}"
        );
        assert!(
            h2.iter()
                .any(|(k, v)| k == "user-agent" && v == "Fetchpath-Test/2.0"),
            "non-secret User-Agent should persist: {h2:?}"
        );

        origin1_task.abort();
        origin2_task.abort();
    }

    #[test]
    fn compressed_response_with_truncated_wire_body_fails_instead_of_succeeding() {
        use std::io::{Read, Write};
        use std::net::TcpListener as StdTcpListener;

        // Valid complete zlib-deflated "hello" stream (13 bytes), but the server
        // declares Content-Length: 100 and closes the TCP connection early.
        let valid_zlib: &[u8] = &[
            0x78, 0x9c, 0xcb, 0x48, 0xcd, 0xc9, 0xc9, 0x07, 0x00, 0x06, 0x2c, 0x02, 0x15,
        ];
        let listener = StdTcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = std::thread::spawn(move || {
            if let Ok((mut sock, _)) = listener.accept() {
                let mut req = [0u8; 2048];
                let _ = sock.read(&mut req);
                let head = "HTTP/1.1 200 OK\r\nContent-Encoding: deflate\r\nContent-Length: 100\r\nConnection: close\r\n\r\n";
                let _ = sock.write_all(head.as_bytes());
                let _ = sock.write_all(valid_zlib);
                let _ = sock.flush();
            }
        });

        let ctx = RequestContext {
            backend: Some(HttpBackendKind::PureRust),
            ..RequestContext::default()
        };
        let budget = GlobalBudget::new(2, 1024 * 1024).unwrap();
        let mut out = Vec::new();
        let err = transfer_resumable(
            &format!("http://{addr}/truncated-deflate"),
            &ctx,
            TransferLimits {
                scheduler: fetchpath_http::Scheduler::Plain,
                ..TransferLimits::default()
            },
            &budget,
            &SegmentMonitor::default(),
            None,
            || false,
            |chunk| {
                out.extend_from_slice(chunk.bytes);
                Ok(())
            },
        )
        .unwrap_err();
        assert!(
            matches!(err, TransferError::Transport(_)),
            "expected Transport error on truncated compressed wire body, got {err:?}"
        );
        let _ = srv.join();
    }
}
