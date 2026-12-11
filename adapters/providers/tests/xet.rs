//! Hugging Face Xet live CAS reconstruction, binary xorb decoding, keyed-BLAKE3
//! Merkle verification, tamper rejection without cache poisoning, warm-cache
//! reuse, and pinned-HTTP fallback (FP-161).

use fetchpath_cache::{CacheConfig, ContentCache, ContentId, Provenance};
use fetchpath_providers::xet_format::{
    CompressionScheme, compute_chunk_hash, compute_file_hash, compute_xorb_hash, encode_xorb_chunk,
    xet_hash_to_hex,
};
use fetchpath_providers::{
    MAX_CONCURRENT_XORB_FETCHES, XetAvailability, XetError, parse, parse_xet_reconstruction,
    reconstruct_xet_file_http, reconstruct_xet_file_parallel, reconstruct_xet_file_with,
    resolve_with, resolve_xet_reconstruction_with,
};
use sha2::{Digest, Sha256};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::thread;
use std::time::Duration;

fn sha256_hex(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

struct XorbFixture {
    xorb_bytes: Vec<u8>,
    xorb_hash: [u8; 32],
    xorb_hash_hex: String,
    file_hash_hex: String,
    chunk_hashes: Vec<[u8; 32]>,
    unpacked_bytes: Vec<u8>,
    file_sha256: String,
}

fn build_xorb_fixture(chunks: &[(&[u8], CompressionScheme)]) -> XorbFixture {
    let mut xorb_bytes = Vec::new();
    let mut unpacked_bytes = Vec::new();
    let mut entries = Vec::with_capacity(chunks.len());
    let mut chunk_hashes = Vec::with_capacity(chunks.len());

    for &(raw, scheme) in chunks {
        let encoded = encode_xorb_chunk(raw, scheme).expect("encode xorb chunk");
        xorb_bytes.extend_from_slice(&encoded);
        unpacked_bytes.extend_from_slice(raw);
        let h = compute_chunk_hash(raw);
        chunk_hashes.push(h);
        entries.push((h, raw.len() as u64));
    }

    let xorb_hash = compute_xorb_hash(&entries);
    let file_hash = compute_file_hash(&entries);
    let file_sha256 = sha256_hex(&unpacked_bytes);

    XorbFixture {
        xorb_bytes,
        xorb_hash,
        xorb_hash_hex: xet_hash_to_hex(&xorb_hash),
        file_hash_hex: xet_hash_to_hex(&file_hash),
        chunk_hashes,
        unpacked_bytes,
        file_sha256,
    }
}

fn build_cas_json(xorb_url: &str, fixture: &XorbFixture, chunk_count: usize) -> Vec<u8> {
    serde_json::to_vec(&serde_json::json!({
        "offset_into_first_range": 0,
        "terms": [{
            "hash": fixture.xorb_hash_hex,
            "unpacked_length": fixture.unpacked_bytes.len(),
            "range": { "start": 0, "end": chunk_count }
        }],
        "fetch_info": {
            fixture.xorb_hash_hex.clone(): [{
                "range": { "start": 0, "end": chunk_count },
                "url": xorb_url,
                "url_range": {
                    "start": 0,
                    "end": fixture.xorb_bytes.len().saturating_sub(1)
                }
            }]
        }
    }))
    .unwrap()
}

struct RangeHttpServer {
    url: String,
    bytes_sent: Arc<AtomicU64>,
    requests: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl Drop for RangeHttpServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn spawn_range_server(body: Vec<u8>) -> RangeHttpServer {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    listener.set_nonblocking(true).unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let bytes_sent = Arc::new(AtomicU64::new(0));
    let requests = Arc::new(AtomicUsize::new(0));

    let stop_bg = Arc::clone(&stop);
    let sent_bg = Arc::clone(&bytes_sent);
    let req_bg = Arc::clone(&requests);
    let body = Arc::new(body);

    let handle = thread::spawn(move || {
        while !stop_bg.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let _ = stream.set_nonblocking(false);
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                    let mut buf = [0u8; 4096];
                    let n = stream.read(&mut buf).unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let mut range: Option<(usize, usize)> = None;
                    for line in req.lines() {
                        if let Some(rest) = line
                            .strip_prefix("Range: bytes=")
                            .or_else(|| line.strip_prefix("range: bytes="))
                            && let Some((a, b)) = rest.trim().split_once('-')
                            && let (Ok(s), Ok(e)) = (a.parse::<usize>(), b.parse::<usize>())
                        {
                            range = Some((s, e.min(body.len().saturating_sub(1))));
                        }
                    }
                    req_bg.fetch_add(1, Ordering::Relaxed);
                    let slice = match range {
                        Some((s, e)) => &body[s..=e],
                        None => &body[..],
                    };
                    let header = match range {
                        Some((s, e)) => format!(
                            "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes {s}-{e}/{}\r\nConnection: close\r\n\r\n",
                            slice.len(),
                            body.len()
                        ),
                        None => format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            slice.len()
                        ),
                    };
                    if stream.write_all(header.as_bytes()).is_ok()
                        && stream.write_all(slice).is_ok()
                    {
                        sent_bg.fetch_add(slice.len() as u64, Ordering::Relaxed);
                    }
                }
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
    });

    RangeHttpServer {
        url: format!("http://{addr}/xorb.bin"),
        bytes_sent,
        requests,
        stop,
        handle: Some(handle),
    }
}

#[test]
fn cas_sha256_never_overrides_listing_sha256() {
    let fixture = build_xorb_fixture(&[(b"hello xet world", CompressionScheme::None)]);
    let cas_json = serde_json::to_vec(&serde_json::json!({
        "offset_into_first_range": 0,
        "expected_sha256": "0".repeat(64),
        "terms": [{
            "hash": fixture.xorb_hash_hex,
            "unpacked_length": fixture.unpacked_bytes.len(),
            "range": { "start": 0, "end": 1 }
        }],
        "fetch_info": {
            fixture.xorb_hash_hex.clone(): [{
                "range": { "start": 0, "end": 1 },
                "url": "https://cdn.example.test/xorb",
                "url_range": { "start": 0, "end": fixture.xorb_bytes.len() - 1 }
            }]
        }
    }))
    .unwrap();

    let plan = parse_xet_reconstruction(
        &cas_json,
        &fixture.file_hash_hex,
        Some(&fixture.file_sha256),
    )
    .expect("valid live CAS reconstruction");
    assert_eq!(
        plan.expected_file_sha256.as_deref(),
        Some(fixture.file_sha256.as_str()),
        "CAS-supplied expected_sha256 must never override the Hub listing SHA-256"
    );

    let plan_no_listing =
        parse_xet_reconstruction(&cas_json, &fixture.file_hash_hex, None).unwrap();
    assert_eq!(
        plan_no_listing.expected_file_sha256, None,
        "CAS-supplied expected_sha256 must be ignored even when listing SHA-256 is absent"
    );

    // Non-zero offset_into_first_range must be rejected so file_hash cannot be bypassed.
    let offset_json = serde_json::to_vec(&serde_json::json!({
        "offset_into_first_range": 1,
        "terms": [{
            "hash": fixture.xorb_hash_hex,
            "unpacked_length": fixture.unpacked_bytes.len(),
            "range": { "start": 0, "end": 1 }
        }],
        "fetch_info": {
            fixture.xorb_hash_hex.clone(): [{
                "range": { "start": 0, "end": 1 },
                "url": "https://cdn.example.test/xorb",
                "url_range": { "start": 0, "end": fixture.xorb_bytes.len() - 1 }
            }]
        }
    }))
    .unwrap();
    assert!(matches!(
        parse_xet_reconstruction(&offset_json, &fixture.file_hash_hex, None),
        Err(XetError::MalformedMetadata(_))
    ));
}

#[test]
fn xet_reconstructs_all_compression_schemes_evicts_tampered_cache_and_enforces_create_only() {
    let c0 = b"raw-uncompressed-chunk-0001".to_vec();
    let c1 = b"repeating-lz4-pattern-".repeat(200);
    let c2: Vec<u8> = (0..4099).map(|i| ((i * 29 + 7) % 251) as u8).collect();
    let fixture = build_xorb_fixture(&[
        (&c0, CompressionScheme::None),
        (&c1, CompressionScheme::Lz4),
        (&c2, CompressionScheme::ByteGrouping4Lz4),
    ]);

    let cas_json = build_cas_json("https://xorb.example.test/obj", &fixture, 3);
    let plan = parse_xet_reconstruction(
        &cas_json,
        &fixture.file_hash_hex,
        Some(&fixture.file_sha256),
    )
    .expect("valid plan");

    let dir = tempfile::tempdir().unwrap();
    let cache_dir = dir.path().join("cache");
    let mut cache = ContentCache::open(
        &cache_dir,
        CacheConfig::new(64 * 1024 * 1024, 16 * 1024 * 1024),
    )
    .unwrap();

    // 1. Tampered xorb payload must fail with XorbDigestMismatch without poisoning cache.
    let mut tampered = fixture.xorb_bytes.clone();
    let last = tampered.len() - 1;
    tampered[last] ^= 0xff;
    let tamper_dest = dir.path().join("tampered.bin");
    let err = reconstruct_xet_file_with(
        &plan,
        &tamper_dest,
        &mut cache,
        Provenance::Public,
        |_, _, _| Ok(tampered.clone()),
    );
    assert!(
        matches!(
            err,
            Err(XetError::FileHashMismatch { .. }
                | XetError::FileDigestMismatch { .. }
                | XetError::MalformedXorb(_))
        ),
        "expected xorb rejection, got {err:?}"
    );
    assert!(!tamper_dest.exists());
    for h in &fixture.chunk_hashes {
        assert!(
            cache
                .lookup(&ContentId::from_xet_chunk_blake3_bytes(*h))
                .is_none(),
            "tampered xorb must never poison chunk cache"
        );
    }
    assert!(
        cache
            .lookup(&ContentId::from_xet_xorb_manifest_bytes(fixture.xorb_hash))
            .is_none(),
        "tampered xorb must never poison manifest cache"
    );

    // 2. Cold reconstruction fetches once, verifies xorb + file hash + SHA-256, caches all chunks.
    let cold_dest = dir.path().join("cold.bin");
    let rep1 = reconstruct_xet_file_with(
        &plan,
        &cold_dest,
        &mut cache,
        Provenance::Public,
        |_, start, end| Ok(fixture.xorb_bytes[start as usize..=end as usize].to_vec()),
    )
    .expect("cold reconstruction");
    assert_eq!(rep1.total_bytes, fixture.unpacked_bytes.len() as u64);
    assert_eq!(rep1.observed_sha256, fixture.file_sha256);
    assert_eq!(rep1.total_chunks, 3);
    assert_eq!(rep1.reused_chunks, 0);
    assert_eq!(rep1.fetched_chunks, 3);
    assert_eq!(rep1.range_requests, 1);
    assert_eq!(std::fs::read(&cold_dest).unwrap(), fixture.unpacked_bytes);

    // 3. Warm reconstruction reuses all 3 chunks with 0 network requests.
    let warm_dest = dir.path().join("warm.bin");
    let rep2 = reconstruct_xet_file_with(
        &plan,
        &warm_dest,
        &mut cache,
        Provenance::Public,
        |_, _, _| Err("network must not be called on warm cache hit".into()),
    )
    .expect("warm reconstruction");
    assert_eq!(rep2.reused_chunks, 3);
    assert_eq!(rep2.reused_bytes, fixture.unpacked_bytes.len() as u64);
    assert_eq!(rep2.fetched_chunks, 0);
    assert_eq!(rep2.fetched_bytes, 0);
    assert_eq!(rep2.range_requests, 0);
    assert_eq!(std::fs::read(&warm_dest).unwrap(), fixture.unpacked_bytes);

    // 4. Tampering with a cached chunk on disk triggers keyed-BLAKE3 eviction and re-fetch.
    let chunk1_id = ContentId::from_xet_chunk_blake3_bytes(fixture.chunk_hashes[1]);
    let cached_path = cache.path_for(&chunk1_id);
    let mut disk_bytes = std::fs::read(&cached_path).unwrap();
    disk_bytes[0] ^= 0x55;
    std::fs::write(&cached_path, &disk_bytes).unwrap();

    let heal_dest = dir.path().join("healed.bin");
    let rep3 = reconstruct_xet_file_with(
        &plan,
        &heal_dest,
        &mut cache,
        Provenance::Public,
        |_, start, end| Ok(fixture.xorb_bytes[start as usize..=end as usize].to_vec()),
    )
    .expect("healed reconstruction");
    assert_eq!(rep3.reused_chunks, 1); // chunk 0 reused before miss on chunk 1
    assert_eq!(rep3.fetched_chunks, 2); // chunks 1 and 2 served from fetched xorb
    assert_eq!(rep3.range_requests, 1);
    assert_eq!(std::fs::read(&heal_dest).unwrap(), fixture.unpacked_bytes);

    // 5. Create-only publication refuses existing destination.
    let conflict = reconstruct_xet_file_with(
        &plan,
        &warm_dest,
        &mut cache,
        Provenance::Public,
        |_, _, _| Ok(fixture.xorb_bytes.clone()),
    );
    assert!(matches!(conflict, Err(XetError::DestinationExists(_))));
}

#[test]
fn xet_http_reconstruction_cold_and_warm_reuses_verified_chunks() {
    let chunks_raw: Vec<Vec<u8>> = (0..6)
        .map(|i| vec![(i as u8).wrapping_mul(37).wrapping_add(11); 65_536])
        .collect();
    let specs: Vec<(&[u8], CompressionScheme)> = chunks_raw
        .iter()
        .enumerate()
        .map(|(i, c)| {
            let scheme = match i % 3 {
                0 => CompressionScheme::None,
                1 => CompressionScheme::Lz4,
                _ => CompressionScheme::ByteGrouping4Lz4,
            };
            (c.as_slice(), scheme)
        })
        .collect();
    let fixture = build_xorb_fixture(&specs);
    let server = spawn_range_server(fixture.xorb_bytes.clone());
    let cas_json = build_cas_json(&server.url, &fixture, specs.len());
    let plan = parse_xet_reconstruction(
        &cas_json,
        &fixture.file_hash_hex,
        Some(&fixture.file_sha256),
    )
    .unwrap();

    let dir = tempfile::tempdir().unwrap();
    let mut cache = ContentCache::open(
        &dir.path().join("cache"),
        CacheConfig::new(64 * 1024 * 1024, 16 * 1024 * 1024),
    )
    .unwrap();

    let cold_dest = dir.path().join("cold_http.bin");
    let rep_cold =
        reconstruct_xet_file_http(&plan, &cold_dest, &mut cache, Provenance::Public).unwrap();
    assert_eq!(rep_cold.observed_sha256, fixture.file_sha256);
    assert_eq!(rep_cold.reused_bytes, 0);
    assert_eq!(rep_cold.fetched_bytes, fixture.unpacked_bytes.len() as u64);
    assert_eq!(server.requests.load(Ordering::Relaxed), 1);
    assert_eq!(
        server.bytes_sent.load(Ordering::Relaxed),
        fixture.xorb_bytes.len() as u64
    );

    let warm_dest = dir.path().join("warm_http.bin");
    let rep_warm =
        reconstruct_xet_file_http(&plan, &warm_dest, &mut cache, Provenance::Public).unwrap();
    assert_eq!(rep_warm.observed_sha256, fixture.file_sha256);
    assert_eq!(rep_warm.reused_bytes, fixture.unpacked_bytes.len() as u64);
    assert_eq!(rep_warm.fetched_bytes, 0);
    assert_eq!(server.requests.load(Ordering::Relaxed), 1);
}

#[test]
fn xet_falls_back_to_pinned_http_when_metadata_or_cas_is_unavailable() {
    let reference =
        parse("https://huggingface.co/org/model/resolve/main/weights.safetensors").unwrap();
    let commit = "1111111111111111111111111111111111111111";
    let listing_json = serde_json::json!({
        "sha": commit,
        "siblings": [{
            "rfilename": "weights.safetensors",
            "size": 1024,
            "lfs": { "size": 1024, "sha256": "a".repeat(64) }
        }]
    });
    let listing = resolve_with(&reference, |_| {
        Ok((200, serde_json::to_vec(&listing_json).unwrap()))
    })
    .unwrap();

    let avail =
        resolve_xet_reconstruction_with(&reference, &listing.commit, &listing.files[0], |_, _| {
            panic!("should not call network when xetHash is absent")
        });
    assert!(matches!(avail, XetAvailability::FallbackPinnedHttp { .. }));

    // With xetHash present, CAS 404 still falls back cleanly.
    let mut file = listing.files[0].clone();
    file.xet_hash = Some("b".repeat(64));
    let avail_404 =
        resolve_xet_reconstruction_with(&reference, &listing.commit, &file, |_, bearer| {
            if bearer.is_none() {
                Ok((
                    200,
                    br#"{"casUrl":"https://cas.example.test","accessToken":"tok"}"#.to_vec(),
                ))
            } else {
                Ok((404, Vec::new()))
            }
        });
    assert!(matches!(
        avail_404,
        XetAvailability::FallbackPinnedHttp { .. }
    ));
}

#[test]
#[ignore = "live network check against public Hugging Face Hub"]
fn live_hub_xet_smoke() {
    let url = "https://huggingface.co/google/bert_uncased_L-2_H-128_A-2/resolve/30b0a37ccaaa32f332884b96992754e246e48c5f/model.safetensors";
    let reference = parse(url).expect("parse url");
    let listing = fetchpath_providers::resolve(&reference).expect("resolve listing");
    let file = listing
        .files
        .iter()
        .find(|f| f.url == url)
        .expect("file in listing");
    eprintln!(
        "listing file: size={:?} sha256={:?} xet_hash={:?}",
        file.size, file.sha256, file.xet_hash
    );
    let avail = fetchpath_providers::resolve_xet_reconstruction(&reference, &listing.commit, file);
    let plan = match avail {
        XetAvailability::Ready(plan) => plan,
        XetAvailability::FallbackPinnedHttp { reason } => panic!("fallback: {reason}"),
    };
    eprintln!(
        "plan: total_bytes={} terms={}",
        plan.total_bytes,
        plan.terms.len()
    );
    let dir = tempfile::tempdir().unwrap();
    let mut cache = ContentCache::open(
        &dir.path().join("cache"),
        CacheConfig::new(128 * 1024 * 1024, 16 * 1024 * 1024),
    )
    .unwrap();
    let cold_dest = dir.path().join("cold.safetensors");
    let rep1 = reconstruct_xet_file_http(&plan, &cold_dest, &mut cache, Provenance::Public)
        .expect("cold live xet reconstruction");
    eprintln!("COLD: {rep1:?}");
    let warm_dest = dir.path().join("warm.safetensors");
    let rep2 = reconstruct_xet_file_http(&plan, &warm_dest, &mut cache, Provenance::Public)
        .expect("warm live xet reconstruction");
    eprintln!("WARM: {rep2:?}");
    assert_eq!(rep1.observed_sha256, rep2.observed_sha256);
    assert_eq!(rep2.fetched_bytes, 0);
    assert_eq!(rep2.reused_bytes, rep1.total_bytes);
}

#[test]
fn parallel_xorb_fetches_bound_concurrency_reuse_warm_cache_and_reject_tamper() {
    let xorb_count = 6usize;
    let mut xorbs = Vec::with_capacity(xorb_count);
    let mut all_entries = Vec::new();
    let mut expected_file = Vec::new();
    let mut terms_json = Vec::new();
    let mut fetch_info_json = Vec::new();

    for i in 0..xorb_count {
        let raw_a = vec![(i as u8).wrapping_mul(37).wrapping_add(11); 8 * 1024];
        let raw_b = vec![(i as u8).wrapping_mul(53).wrapping_add(29); 8 * 1024];
        let fixture = build_xorb_fixture(&[
            (&raw_a, CompressionScheme::Lz4),
            (&raw_b, CompressionScheme::ByteGrouping4Lz4),
        ]);
        all_entries.push((fixture.chunk_hashes[0], raw_a.len() as u64));
        all_entries.push((fixture.chunk_hashes[1], raw_b.len() as u64));
        expected_file.extend_from_slice(&fixture.unpacked_bytes);
        terms_json.push(format!(
            r#"{{"hash":"{}","unpacked_length":{},"range":{{"start":0,"end":2}}}}"#,
            fixture.xorb_hash_hex,
            fixture.unpacked_bytes.len()
        ));
        fetch_info_json.push(format!(
            r#""{}":[{{"range":{{"start":0,"end":2}},"url":"https://cas.example.test/xorb/{i}","url_range":{{"start":0,"end":{}}}}}]"#,
            fixture.xorb_hash_hex,
            fixture.xorb_bytes.len() - 1
        ));
        xorbs.push(fixture);
    }

    let file_hash_hex = xet_hash_to_hex(&compute_file_hash(&all_entries));
    let expected_sha256 = sha256_hex(&expected_file);
    let recon_json = format!(
        r#"{{"offset_into_first_range":0,"terms":[{}],"fetch_info":{{{}}}}}"#,
        terms_json.join(","),
        fetch_info_json.join(",")
    );
    let plan = parse_xet_reconstruction(
        recon_json.as_bytes(),
        &file_hash_hex,
        Some(&expected_sha256),
    )
    .expect("parse multi-xorb plan");

    let dir = tempfile::tempdir().unwrap();
    let mut cache = ContentCache::open(
        &dir.path().join("cache"),
        CacheConfig::new(64 * 1024 * 1024, 16 * 1024 * 1024),
    )
    .unwrap();

    // 1. Cold parallel fetch: verify concurrency >= 2 and <= MAX_CONCURRENT_XORB_FETCHES.
    let active = Arc::new(AtomicUsize::new(0));
    let peak = Arc::new(AtomicUsize::new(0));
    let calls = Arc::new(AtomicUsize::new(0));
    let xorb_payloads: Arc<Vec<Vec<u8>>> =
        Arc::new(xorbs.iter().map(|x| x.xorb_bytes.clone()).collect());

    let cold_dest = dir.path().join("parallel-cold.bin");
    let rep_cold = reconstruct_xet_file_parallel(
        &plan,
        &cold_dest,
        &mut cache,
        Provenance::Public,
        |url, start, end| {
            let now_active = active.fetch_add(1, Ordering::SeqCst) + 1;
            peak.fetch_max(now_active, Ordering::SeqCst);
            calls.fetch_add(1, Ordering::SeqCst);
            thread::sleep(Duration::from_millis(60));
            let idx: usize = url.rsplit('/').next().unwrap().parse().unwrap();
            let slice = xorb_payloads[idx][start as usize..=end as usize].to_vec();
            active.fetch_sub(1, Ordering::SeqCst);
            Ok(slice)
        },
    )
    .expect("cold parallel reconstruction");

    let observed_peak = peak.load(Ordering::SeqCst);
    assert!(
        observed_peak >= 2,
        "expected concurrent xorb fetches, observed peak {observed_peak}"
    );
    assert!(
        observed_peak <= MAX_CONCURRENT_XORB_FETCHES,
        "peak concurrency {observed_peak} exceeded cap {MAX_CONCURRENT_XORB_FETCHES}"
    );
    assert_eq!(rep_cold.range_requests, xorb_count);
    assert_eq!(rep_cold.observed_sha256, expected_sha256);
    assert_eq!(std::fs::read(&cold_dest).unwrap(), expected_file);

    // 2. Warm parallel fetch: 0 network calls, 100% cache reuse.
    let warm_calls = Arc::new(AtomicUsize::new(0));
    let warm_dest = dir.path().join("parallel-warm.bin");
    let rep_warm = reconstruct_xet_file_parallel(
        &plan,
        &warm_dest,
        &mut cache,
        Provenance::Public,
        |_, _, _| {
            warm_calls.fetch_add(1, Ordering::SeqCst);
            Err("warm cache must not fetch".into())
        },
    )
    .expect("warm parallel reconstruction");
    assert_eq!(warm_calls.load(Ordering::SeqCst), 0);
    assert_eq!(rep_warm.fetched_bytes, 0);
    assert_eq!(rep_warm.reused_bytes, expected_file.len() as u64);
    assert_eq!(rep_warm.observed_sha256, expected_sha256);

    // 3. Partly cached (xorbs 1..=4 cached, 0 and 5 not): only the two missing
    //    ranges are fetched and the thread cap still holds.
    let sub_entries: Vec<_> = all_entries[2..10].to_vec();
    let sub_plan = parse_xet_reconstruction(
        format!(
            r#"{{"offset_into_first_range":0,"terms":[{}],"fetch_info":{{{}}}}}"#,
            terms_json[1..5].join(","),
            fetch_info_json[1..5].join(",")
        )
        .as_bytes(),
        &xet_hash_to_hex(&compute_file_hash(&sub_entries)),
        Some(&sha256_hex(&expected_file[16 * 1024..80 * 1024])),
    )
    .expect("parse sub plan");
    let mut partial_cache = ContentCache::open(
        &dir.path().join("partial-cache"),
        CacheConfig::new(64 * 1024 * 1024, 16 * 1024 * 1024),
    )
    .unwrap();
    let fetch_slice = |url: &str, start: u64, end: u64| {
        let idx: usize = url.rsplit('/').next().unwrap().parse().unwrap();
        (
            idx,
            xorb_payloads[idx][start as usize..=end as usize].to_vec(),
        )
    };
    reconstruct_xet_file_parallel(
        &sub_plan,
        &dir.path().join("partial-seed.bin"),
        &mut partial_cache,
        Provenance::Public,
        |url, start, end| Ok(fetch_slice(url, start, end).1),
    )
    .expect("seed partial cache");
    let fetched_idx = std::sync::Mutex::new(Vec::new());
    let partial_active = AtomicUsize::new(0);
    let partial_peak = AtomicUsize::new(0);
    let rep_partial = reconstruct_xet_file_parallel(
        &plan,
        &dir.path().join("parallel-partial.bin"),
        &mut partial_cache,
        Provenance::Public,
        |url, start, end| {
            let now = partial_active.fetch_add(1, Ordering::SeqCst) + 1;
            partial_peak.fetch_max(now, Ordering::SeqCst);
            thread::sleep(Duration::from_millis(30));
            let (idx, slice) = fetch_slice(url, start, end);
            fetched_idx.lock().unwrap().push(idx);
            partial_active.fetch_sub(1, Ordering::SeqCst);
            Ok(slice)
        },
    )
    .expect("partly cached parallel reconstruction");
    let mut fetched_idx = fetched_idx.into_inner().unwrap();
    fetched_idx.sort_unstable();
    assert_eq!(fetched_idx, [0, 5], "cached ranges must not be fetched");
    assert!(partial_peak.load(Ordering::SeqCst) <= MAX_CONCURRENT_XORB_FETCHES);
    assert_eq!(rep_partial.range_requests, 2);
    assert_eq!(rep_partial.observed_sha256, expected_sha256);

    // 4. Tampered xorb in a fresh cache fails closed without publishing or poisoning.
    let mut tamper_cache = ContentCache::open(
        &dir.path().join("tamper-cache"),
        CacheConfig::new(64 * 1024 * 1024, 16 * 1024 * 1024),
    )
    .unwrap();
    let tamper_dest = dir.path().join("parallel-tamper.bin");
    let err = reconstruct_xet_file_parallel(
        &plan,
        &tamper_dest,
        &mut tamper_cache,
        Provenance::Public,
        |url, start, end| {
            let idx: usize = url.rsplit('/').next().unwrap().parse().unwrap();
            let mut slice = xorb_payloads[idx][start as usize..=end as usize].to_vec();
            if idx == 2 {
                let last = slice.len() - 1;
                slice[last] ^= 0xFF;
            }
            Ok(slice)
        },
    )
    .expect_err("tampered xorb must fail closed");
    assert!(
        matches!(
            err,
            XetError::MalformedXorb(_)
                | XetError::FileHashMismatch { .. }
                | XetError::FileDigestMismatch { .. }
        ),
        "unexpected tamper error: {err:?}"
    );
    assert!(!tamper_dest.exists(), "tampered file must not be published");
    for hash in &xorbs[2].chunk_hashes {
        assert!(
            tamper_cache
                .lookup(&ContentId::from_xet_chunk_blake3_bytes(*hash))
                .is_none(),
            "tampered xorb chunks must not reach the cache"
        );
    }
    let leftover_staging = std::fs::read_dir(dir.path())
        .unwrap()
        .filter_map(Result::ok)
        .any(|entry| entry.file_name().to_string_lossy().ends_with(".part"));
    assert!(
        !leftover_staging,
        "failed reconstruction must not leave staging"
    );
}
