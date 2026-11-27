use fetchpath_http::{
    ConnectionPool, GlobalBudget, HttpBackendKind, PoolKey, RequestContext, ResumePoint,
    SegmentMonitor, TransferLimits, transfer_resumable,
};
use serde_json::json;
use std::fs::OpenOptions;
use std::io::{self, Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

/// Positional write that loops until every byte is written, like the engine's.
fn write_all_at(file: &std::fs::File, mut bytes: &[u8], mut offset: u64) -> io::Result<()> {
    while !bytes.is_empty() {
        #[cfg(windows)]
        let written = std::os::windows::fs::FileExt::seek_write(file, bytes, offset)?;
        #[cfg(unix)]
        let written = std::os::unix::fs::FileExt::write_at(file, bytes, offset)?;
        if written == 0 {
            return Err(io::ErrorKind::WriteZero.into());
        }
        bytes = &bytes[written..];
        offset += written as u64;
    }
    Ok(())
}

fn main() {
    if let Err(error) = run() {
        eprintln!("{error}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), Box<dyn std::error::Error>> {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().is_some_and(|arg| arg == "--pool-batch") {
        let files: usize = args.get(1).and_then(|s| s.parse().ok()).unwrap_or(50);
        let handshake_ms: u64 = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(5);
        let reps: usize = args.get(3).and_then(|s| s.parse().ok()).unwrap_or(3);
        return run_pool_batch(files, handshake_ms, reps);
    }
    #[cfg(feature = "bench-fixtures")]
    if args.first().is_some_and(|arg| arg == "--serve-tls-matrix") {
        let payload_path = args
            .get(1)
            .ok_or("usage: --serve-tls-matrix PAYLOAD_PATH CA_OUT_PATH")?;
        let ca_out = args
            .get(2)
            .ok_or("usage: --serve-tls-matrix PAYLOAD_PATH CA_OUT_PATH")?;
        return serve_tls_matrix(payload_path, ca_out);
    }
    let mut http2_prior_knowledge = false;
    let mut backend: Option<HttpBackendKind> = None;
    let mut tls_ca_pem: Option<Vec<u8>> = None;
    let mut resume = None;
    while let Some(flag) = args.first().cloned() {
        match flag.as_str() {
            "--http2-prior-knowledge" => {
                http2_prior_knowledge = true;
                args.remove(0);
            }
            "--backend" => {
                if args.len() < 2 {
                    return Err("--backend requires rust|curl".into());
                }
                backend = Some(match args[1].as_str() {
                    "rust" | "pure-rust" => HttpBackendKind::PureRust,
                    "curl" | "libcurl" => HttpBackendKind::Libcurl,
                    other => return Err(format!("unknown backend: {other}").into()),
                });
                args.drain(..2);
            }
            "--ca-pem" => {
                if args.len() < 2 {
                    return Err("--ca-pem requires a file path".into());
                }
                tls_ca_pem = Some(std::fs::read(&args[1])?);
                args.drain(..2);
            }
            "--resume" => {
                if args.len() < 6 {
                    return Err("usage: --resume OFFSET ETAG TOTAL PREFIX URL OUTPUT".into());
                }
                let point = ResumePoint {
                    offset: args[1].parse()?,
                    strong_etag: args[2].clone(),
                    expected_total: Some(args[3].parse()?),
                    completed_extents: Vec::new(),
                };
                let prefix = PathBuf::from(&args[4]);
                if std::fs::metadata(&prefix)?.len() != point.offset {
                    return Err("prefix length differs from resume offset".into());
                }
                args.drain(..5);
                resume = Some((point, prefix));
            }
            _ => break,
        }
    }
    if args.len() != 2 {
        return Err("usage: fetchpath-http-bench [--backend rust|curl] [--ca-pem PATH] [--http2-prior-knowledge] [--resume OFFSET ETAG TOTAL PREFIX] URL OUTPUT".into());
    }
    let destination = PathBuf::from(&args[1]);
    let mut file = OpenOptions::new()
        .create_new(true)
        .read(true)
        .write(true)
        .open(&destination)?;
    if let Some((_, prefix)) = &resume {
        io::copy(&mut std::fs::File::open(prefix)?, &mut file)?;
    }
    let mut limits = TransferLimits::default();
    // Benchmark-only overrides, to compare receive buffers and concurrency.
    if let Some(kib) = std::env::var("FETCHPATH_BENCH_BUFFER_KIB")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
    {
        limits.receive_buffer_bytes = kib * 1024;
    }
    if let Some(lanes) = std::env::var("FETCHPATH_BENCH_MAX_LANES")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
    {
        limits.max_concurrency = lanes;
    }
    let budget = GlobalBudget::new(
        limits.max_active_requests.max(limits.max_concurrency),
        limits.max_buffered_bytes,
    )?;
    let resolved_backend = HttpBackendKind::resolve(backend);
    let started = Instant::now();
    let report = transfer_resumable(
        &args[0],
        &RequestContext {
            http2_prior_knowledge,
            backend: Some(resolved_backend),
            tls_ca_pem,
            ..RequestContext::default()
        },
        limits,
        &budget,
        &SegmentMonitor::default(),
        resume.as_ref().map(|(point, _)| point),
        || false,
        |chunk| write_all_at(&file, chunk.bytes, chunk.offset),
    )?;
    let elapsed_ms = (started.elapsed().as_secs_f64() * 1000.0 * 100.0).round() / 100.0;
    file.sync_all()?;
    println!(
        "{}",
        json!({
            "backend": resolved_backend.as_str(),
            "elapsedMs": elapsed_ms,
            "bytes": report.bytes,
            "totalBytes": report.total_bytes,
            "preferredProtocol": report.preferred_protocol.as_str(),
            "negotiatedProtocol": report.negotiated_protocol.as_str(),
            "fallbackReasons": report.fallback_reasons,
            "usedRanges": report.used_ranges,
            "adaptive": report.adaptive,
            "peakConcurrency": report.peak_concurrency,
            "splits": report.splits,
            "replacements": report.replacements,
            "retries": report.retries,
            "throttles": report.throttles,
            "requests": report.requests,
            "connectionsOpened": report.connections_opened,
            "scheduler": format!("{:?}", limits.scheduler),
            "receiveBufferBytes": limits.receive_buffer_bytes,
            "budget": {
                "maxActiveRequests": limits.max_active_requests,
                "maxBufferedBytes": limits.max_buffered_bytes,
                "peakActiveRequests": report.budget.peak_active_requests,
                "peakBufferedBytes": report.budget.peak_buffered_bytes,
            },
            "observations": report.observations.iter().map(|observation| json!({
                "concurrency": observation.concurrency,
                "bytes": observation.bytes,
                "elapsedMs": observation.elapsed_ms,
            })).collect::<Vec<_>>(),
        })
    );
    Ok(())
}

fn run_pool_batch(
    files: usize,
    handshake_ms: u64,
    reps: usize,
) -> Result<(), Box<dyn std::error::Error>> {
    let body = vec![0x42_u8; 16 * 1024];
    let handshake = Duration::from_millis(handshake_ms);
    let mut seq_runs = Vec::new();
    let mut conc_runs = Vec::new();

    for concurrency in [1usize, 4usize] {
        for rep in 0..reps {
            let iso = measure_batch(files, concurrency, &body, handshake, false)?;
            let pooled = measure_batch(files, concurrency, &body, handshake, true)?;
            let entry = json!({
                "rep": rep + 1,
                "isolatedMs": iso.0,
                "isolatedTcpAccepts": iso.1,
                "isolatedCurlConnects": iso.2,
                "pooledMs": pooled.0,
                "pooledTcpAccepts": pooled.1,
                "pooledCurlConnects": pooled.2,
            });
            if concurrency == 1 {
                seq_runs.push((iso.0, pooled.0, entry));
            } else {
                conc_runs.push((iso.0, pooled.0, entry));
            }
        }
    }

    let summarize = |runs: &[(f64, f64, serde_json::Value)]| {
        let mut iso: Vec<f64> = runs.iter().map(|r| r.0).collect();
        let mut pooled: Vec<f64> = runs.iter().map(|r| r.1).collect();
        iso.sort_by(f64::total_cmp);
        pooled.sort_by(f64::total_cmp);
        let iso_med = iso[iso.len() / 2];
        let pooled_med = pooled[pooled.len() / 2];
        let reduction_pct = (1.0 - pooled_med / iso_med) * 100.0;
        json!({
            "isolatedMedianMs": (iso_med * 100.0).round() / 100.0,
            "pooledMedianMs": (pooled_med * 100.0).round() / 100.0,
            "wallTimeReductionPct": (reduction_pct * 10.0).round() / 10.0,
            "runs": runs.iter().map(|r| r.2.clone()).collect::<Vec<_>>(),
        })
    };

    println!(
        "{}",
        serde_json::to_string_pretty(&json!({
            "benchmark": "fp151-pool-batch",
            "files": files,
            "fileBytes": body.len(),
            "connectHandshakeMs": handshake_ms,
            "reps": reps,
            "sequential": summarize(&seq_runs),
            "concurrent4": summarize(&conc_runs),
        }))?
    );
    Ok(())
}

fn measure_batch(
    files: usize,
    concurrency: usize,
    body: &[u8],
    handshake: Duration,
    use_pool: bool,
) -> Result<(f64, usize, u32), Box<dyn std::error::Error>> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let addr = listener.local_addr()?;
    listener.set_nonblocking(true)?;
    let accepts = Arc::new(AtomicUsize::new(0));
    let stop = Arc::new(AtomicBool::new(false));
    let accepts_w = Arc::clone(&accepts);
    let stop_w = Arc::clone(&stop);
    let payload = body.to_vec();

    let server = std::thread::spawn(move || {
        let mut handlers = Vec::new();
        while !stop_w.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    accepts_w.fetch_add(1, Ordering::SeqCst);
                    let stop = Arc::clone(&stop_w);
                    let body = payload.clone();
                    handlers.push(std::thread::spawn(move || {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_millis(200)));
                        if !handshake.is_zero() {
                            std::thread::sleep(handshake);
                        }
                        while !stop.load(Ordering::Relaxed) {
                            let mut req = Vec::new();
                            let mut buf = [0_u8; 1024];
                            let mut ok = true;
                            while !req.windows(4).any(|w| w == b"\r\n\r\n") {
                                if stop.load(Ordering::Relaxed) {
                                    ok = false;
                                    break;
                                }
                                match stream.read(&mut buf) {
                                    Ok(0) => {
                                        ok = false;
                                        break;
                                    }
                                    Ok(n) => req.extend_from_slice(&buf[..n]),
                                    Err(e)
                                        if matches!(
                                            e.kind(),
                                            io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                                        ) =>
                                    {
                                        continue;
                                    }
                                    Err(_) => {
                                        ok = false;
                                        break;
                                    }
                                }
                            }
                            if !ok {
                                break;
                            }
                            let head = format!(
                                "HTTP/1.1 200 OK\r\nETag: \"bench-v1\"\r\nContent-Length: {}\r\nConnection: keep-alive\r\n\r\n",
                                body.len()
                            );
                            if stream.write_all(head.as_bytes()).is_err()
                                || stream.write_all(&body).is_err()
                            {
                                break;
                            }
                        }
                    }));
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(1));
                }
                Err(_) => break,
            }
        }
        for h in handlers {
            let _ = h.join();
        }
    });

    let pool = ConnectionPool::new();
    let partition = use_pool.then(|| pool.partition(PoolKey::public("user")).unwrap());
    let next = Arc::new(AtomicUsize::new(0));
    let curl_connects = Arc::new(AtomicUsize::new(0));
    let started = Instant::now();
    let expected_len = body.len() as u64;
    let mut workers = Vec::new();
    for _ in 0..concurrency {
        let part = partition.clone();
        let next = Arc::clone(&next);
        let connects = Arc::clone(&curl_connects);
        workers.push(std::thread::spawn(move || {
            let limits = TransferLimits::default();
            let budget = GlobalBudget::new(8, 32 * 1024 * 1024).unwrap();
            let ctx = RequestContext {
                pool: part,
                ..RequestContext::default()
            };
            loop {
                let i = next.fetch_add(1, Ordering::Relaxed);
                if i >= files {
                    break;
                }
                let mut got = 0u64;
                let report = transfer_resumable(
                    &format!("http://{addr}/item-{i}.bin"),
                    &ctx,
                    limits,
                    &budget,
                    &SegmentMonitor::default(),
                    None,
                    || false,
                    |chunk| {
                        got += chunk.bytes.len() as u64;
                        Ok(())
                    },
                )
                .unwrap();
                assert_eq!(got, expected_len);
                connects.fetch_add(report.connections_opened as usize, Ordering::Relaxed);
            }
        }));
    }
    for w in workers {
        w.join().unwrap();
    }
    let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
    let tcp_accepts = accepts.load(Ordering::SeqCst);
    stop.store(true, Ordering::SeqCst);
    let _ = server.join();
    Ok((
        (elapsed_ms * 100.0).round() / 100.0,
        tcp_accepts,
        curl_connects.load(Ordering::SeqCst) as u32,
    ))
}

#[cfg(feature = "bench-fixtures")]
fn serve_tls_matrix(payload_path: &str, ca_out: &str) -> Result<(), Box<dyn std::error::Error>> {
    use bytes::Bytes;
    use http::{HeaderValue, Request, Response, StatusCode};
    use http_body_util::Full;
    use hyper::service::service_fn;
    use hyper_util::rt::{TokioExecutor, TokioIo};
    use rcgen::{
        BasicConstraints, CertificateParams, DistinguishedName, ExtendedKeyUsagePurpose, IsCa,
        Issuer, KeyPair, KeyUsagePurpose, SanType,
    };
    use rustls::ServerConfig;
    use rustls::crypto::aws_lc_rs;
    use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};
    use tokio::net::{TcpListener as AsyncTcpListener, UdpSocket};
    use tokio_rustls::TlsAcceptor;

    let body = Bytes::from(std::fs::read(payload_path)?);
    let mut ca_params = CertificateParams::default();
    ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    ca_params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
    let mut dn = DistinguishedName::new();
    dn.push(rcgen::DnType::CommonName, "Fetchpath Bench Matrix CA");
    ca_params.distinguished_name = dn;
    let ca_key = KeyPair::generate()?;
    let ca_cert = ca_params.self_signed(&ca_key)?;
    let issuer = Issuer::from_params(&ca_params, &ca_key);

    let mut leaf_params = CertificateParams::new(vec!["localhost".to_owned()])?;
    leaf_params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
    leaf_params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
    leaf_params
        .subject_alt_names
        .push(SanType::IpAddress(std::net::IpAddr::V4(
            std::net::Ipv4Addr::LOCALHOST,
        )));
    let leaf_key = KeyPair::generate()?;
    let leaf_cert = leaf_params.signed_by(&leaf_key, &issuer)?;
    std::fs::write(ca_out, ca_cert.pem())?;

    let chain = vec![leaf_cert.der().clone(), ca_cert.der().clone()];
    let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(leaf_key.serialize_der()));

    let parse_range = |raw: Option<&str>, total: usize| -> Option<(usize, usize)> {
        let raw = raw?.strip_prefix("bytes=")?;
        let (s, e) = raw.split_once('-')?;
        let start: usize = s.parse().ok()?;
        let end: usize = if e.is_empty() {
            total.checked_sub(1)?
        } else {
            e.parse::<usize>().ok()?.min(total.checked_sub(1)?)
        };
        (start <= end && end < total).then_some((start, end))
    };

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .worker_threads(2)
        .build()?;

    let (h2_port, h3_port, blocked_port) = rt.block_on(async {
        let make_tcp = |alpn: Vec<Vec<u8>>, body: Bytes| {
            let chain = chain.clone();
            let key = key.clone_key();
            async move {
                let mut cfg =
                    ServerConfig::builder_with_provider(Arc::new(aws_lc_rs::default_provider()))
                        .with_safe_default_protocol_versions()
                        .unwrap()
                        .with_no_client_auth()
                        .with_single_cert(chain, key)
                        .unwrap();
                cfg.alpn_protocols = alpn;
                let acceptor = TlsAcceptor::from(Arc::new(cfg));
                let listener = AsyncTcpListener::bind("127.0.0.1:0").await.unwrap();
                let addr = listener.local_addr().unwrap();
                tokio::spawn(async move {
                    while let Ok((stream, _)) = listener.accept().await {
                        let acceptor = acceptor.clone();
                        let body = body.clone();
                        tokio::spawn(async move {
                            let Ok(tls) = acceptor.accept(stream).await else {
                                return;
                            };
                            let is_h2 = tls.get_ref().1.alpn_protocol() == Some(b"h2".as_slice());
                            let io = TokioIo::new(tls);
                            let svc = service_fn(move |req: Request<hyper::body::Incoming>| {
                                let body = body.clone();
                                async move {
                                    let range = req
                                        .headers()
                                        .get(http::header::RANGE)
                                        .and_then(|v| v.to_str().ok());
                                    let total = body.len();
                                    let resp = if let Some((start, end)) = parse_range(range, total)
                                    {
                                        let slice = body.slice(start..=end);
                                        Response::builder()
                                            .status(StatusCode::PARTIAL_CONTENT)
                                            .header("etag", "\"matrix-v1\"")
                                            .header("content-length", slice.len().to_string())
                                            .header(
                                                "content-range",
                                                format!("bytes {start}-{end}/{total}"),
                                            )
                                            .body(Full::new(slice))
                                            .unwrap()
                                    } else {
                                        Response::builder()
                                            .status(StatusCode::OK)
                                            .header("etag", "\"matrix-v1\"")
                                            .header("content-length", total.to_string())
                                            .body(Full::new(body))
                                            .unwrap()
                                    };
                                    Ok::<_, hyper::Error>(resp)
                                }
                            });
                            if is_h2 {
                                let _ =
                                    hyper::server::conn::http2::Builder::new(TokioExecutor::new())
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
                addr
            }
        };

        let h2_addr = make_tcp(vec![b"h2".to_vec(), b"http/1.1".to_vec()], body.clone()).await;

        let blocked_addr = make_tcp(vec![b"h2".to_vec(), b"http/1.1".to_vec()], body.clone()).await;
        let blackhole = UdpSocket::bind(blocked_addr).await.unwrap();
        tokio::spawn(async move {
            let mut buf = [0u8; 2048];
            while blackhole.recv_from(&mut buf).await.is_ok() {}
        });

        let mut h3_tls =
            ServerConfig::builder_with_provider(Arc::new(aws_lc_rs::default_provider()))
                .with_protocol_versions(&[&rustls::version::TLS13])
                .unwrap()
                .with_no_client_auth()
                .with_single_cert(chain.clone(), key.clone_key())
                .unwrap();
        h3_tls.alpn_protocols = vec![b"h3".to_vec()];
        let quic_srv = quinn::crypto::rustls::QuicServerConfig::try_from(h3_tls).unwrap();
        let endpoint = quinn::Endpoint::server(
            quinn::ServerConfig::with_crypto(Arc::new(quic_srv)),
            "127.0.0.1:0".parse().unwrap(),
        )
        .unwrap();
        let h3_addr = endpoint.local_addr().unwrap();
        let h3_body = body.clone();
        tokio::spawn(async move {
            while let Some(incoming) = endpoint.accept().await {
                let body = h3_body.clone();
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
                        tokio::spawn(async move {
                            let Ok((req, mut stream)) = resolver.resolve_request().await else {
                                return;
                            };
                            let range = req
                                .headers()
                                .get(http::header::RANGE)
                                .and_then(|v| v.to_str().ok());
                            let total = body.len();
                            let (status, payload, cr) =
                                if let Some((start, end)) = parse_range(range, total) {
                                    (
                                        StatusCode::PARTIAL_CONTENT,
                                        body.slice(start..=end),
                                        Some(format!("bytes {start}-{end}/{total}")),
                                    )
                                } else {
                                    (StatusCode::OK, body.clone(), None)
                                };
                            let mut builder = Response::builder()
                                .status(status)
                                .header("etag", "\"matrix-v1\"")
                                .header(
                                    "content-length",
                                    HeaderValue::from_str(&payload.len().to_string()).unwrap(),
                                );
                            if let Some(cr) = cr {
                                builder = builder
                                    .header("content-range", HeaderValue::from_str(&cr).unwrap());
                            }
                            if stream
                                .send_response(builder.body(()).unwrap())
                                .await
                                .is_err()
                            {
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

        (h2_addr.port(), h3_addr.port(), blocked_addr.port())
    });

    println!(
        "{}",
        json!({
            "httpsH2Url": format!("https://127.0.0.1:{h2_port}/fixture"),
            "httpsH3Url": format!("https://127.0.0.1:{h3_port}/fixture"),
            "blockedUdpUrl": format!("https://127.0.0.1:{blocked_port}/fixture"),
            "caPem": ca_out,
        })
    );
    let _ = io::stdout().flush();
    let mut line = String::new();
    let _ = io::stdin().read_line(&mut line);
    Ok(())
}
