//! Hugging Face Xet live CAS reconstruction, binary xorb decoding, keyed-BLAKE3
//! Merkle verification, tamper rejection without cache poisoning, warm-cache
//! reuse, and pinned-HTTP fallback (FP-161).

use fetchpath_cache::{CacheConfig, ContentCache, ContentId, Provenance};
use fetchpath_providers::xet_format::{
    CompressionScheme, compute_chunk_hash, compute_file_hash, compute_xorb_hash, encode_xorb_chunk,
    xet_hash_to_hex,
};
use fetchpath_providers::{
    XetAvailability, XetError, parse, parse_xet_reconstruction, reconstruct_xet_file_http,
    reconstruct_xet_file_with, resolve_with, resolve_xet_reconstruction_with,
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
