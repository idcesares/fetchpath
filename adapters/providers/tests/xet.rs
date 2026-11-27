//! Hugging Face Xet chunk-deduplication verification, tamper eviction,
//! pinned-HTTP fallback, and paired version-update transfer benchmark (FP-155).

use fetchpath_cache::{CacheConfig, ContentCache, ContentId, Provenance};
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
use std::time::{Duration, Instant};

fn sha256_hex(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn build_xet_json(
    xorb_url: &str,
    xorb_bytes: &[u8],
    chunks: &[(usize, usize)],
    expected_file_sha256: Option<&str>,
) -> Vec<u8> {
    let mut chunk_entries = Vec::with_capacity(chunks.len());
    let mut unpacked_len = 0u64;
    for &(offset, len) in chunks {
        let slice = &xorb_bytes[offset..offset + len];
        unpacked_len += len as u64;
        chunk_entries.push(serde_json::json!({
            "sha256": sha256_hex(slice),
            "size": len as u64,
            "byte_offset": offset as u64,
        }));
    }
    let xorb_hash = sha256_hex(xorb_bytes);
    let file_hash = sha256_hex(xorb_hash.as_bytes());
    let mut doc = serde_json::json!({
        "file_hash": file_hash,
        "terms": [{
            "hash": xorb_hash,
            "unpacked_length": unpacked_len,
            "chunks": chunk_entries,
        }],
        "fetch_info": {
            xorb_hash: [{
                "url": xorb_url,
                "url_range": {
                    "start": 0,
                    "end": (xorb_bytes.len().saturating_sub(1)) as u64
                }
            }]
        }
    });
    if let Some(sha) = expected_file_sha256 {
        doc["expected_sha256"] = serde_json::Value::String(sha.to_owned());
    }
    serde_json::to_vec(&doc).unwrap()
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

/// Spawns a local HTTP/1.1 Range server optionally pacing responses at
/// `bytes_per_sec` to simulate a realistic WAN / hub transfer link.
fn spawn_range_server(body: Vec<u8>, bytes_per_sec: Option<u64>) -> RangeHttpServer {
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
                            "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {s}-{e}/{}\r\nContent-Length: {}\r\nAccept-Ranges: bytes\r\nConnection: close\r\n\r\n",
                            body.len(),
                            slice.len()
                        ),
                        None => format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nAccept-Ranges: bytes\r\nConnection: close\r\n\r\n",
                            slice.len()
                        ),
                    };
                    if stream.write_all(header.as_bytes()).is_err() {
                        continue;
                    }
                    let started = Instant::now();
                    let mut written = 0usize;
                    for chunk in slice.chunks(64 * 1024) {
                        if stream.write_all(chunk).is_err() {
                            break;
                        }
                        written += chunk.len();
                        sent_bg.fetch_add(chunk.len() as u64, Ordering::Relaxed);
                        if let Some(bps) = bytes_per_sec {
                            let target = Duration::from_secs_f64(written as f64 / bps as f64);
                            let elapsed = started.elapsed();
                            if target > elapsed {
                                thread::sleep(target - elapsed);
                            }
                        }
                    }
                    let _ = stream.flush();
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
fn xet_hash_extracted_from_listing_and_falls_back_cleanly_when_unavailable() {
    let xet_hex = "ab".repeat(32);
    let sha_hex = "cd".repeat(32);
    let listing_json = serde_json::json!({
        "sha": "1".repeat(40),
        "siblings": [
            {
                "rfilename": "weights.safetensors",
                "size": 1024,
                "lfs": { "sha256": sha_hex, "size": 1024 },
                "xetHash": xet_hex.to_ascii_uppercase()
            },
            {
                "rfilename": "README.md",
                "size": 128
            }
        ]
    });
    let reference = parse("hf://org/model").unwrap();
    let listing = resolve_with(&reference, |_| {
        Ok((200, serde_json::to_vec(&listing_json).unwrap()))
    })
    .unwrap();

    assert_eq!(listing.files[0].xet_hash.as_deref(), Some(xet_hex.as_str()));
    assert_eq!(listing.files[1].xet_hash, None);

    // File with no xet_hash falls back cleanly to pinned HTTP.
    let no_xet =
        resolve_xet_reconstruction_with(&reference, &listing.commit, &listing.files[1], |_, _| {
            panic!("should not query CAS when xet_hash is absent")
        });
    assert!(matches!(no_xet, XetAvailability::FallbackPinnedHttp { .. }));

    // File with xet_hash when xet-read-token returns 404 falls back cleanly to pinned HTTP.
    let unavailable =
        resolve_xet_reconstruction_with(&reference, &listing.commit, &listing.files[0], |_, _| {
            Ok((404, Vec::new()))
        });
    assert!(matches!(
        unavailable,
        XetAvailability::FallbackPinnedHttp { .. }
    ));
}

#[test]
fn xet_chunk_verification_rejects_corrupt_chunks_and_recovers_from_tampered_cache() {
    let dir = tempfile::tempdir().unwrap();
    let mut cache = ContentCache::open(
        &dir.path().join("cache"),
        CacheConfig::new(64 * 1024 * 1024, 16 * 1024 * 1024),
    )
    .unwrap();

    let chunk0 = vec![0x11u8; 64 * 1024];
    let chunk1 = vec![0x22u8; 64 * 1024];
    let mut full = Vec::new();
    full.extend_from_slice(&chunk0);
    full.extend_from_slice(&chunk1);
    let full_sha = sha256_hex(&full);

    let json = build_xet_json(
        "http://127.0.0.1:9/xorb",
        &full,
        &[(0, chunk0.len()), (chunk0.len(), chunk1.len())],
        Some(&full_sha),
    );
    let plan = parse_xet_reconstruction(&json, None, None).unwrap();

    // 1) Corrupt chunk bytes from network must fail closed without publishing or caching.
    let bad_dest = dir.path().join("corrupt.bin");
    let err = reconstruct_xet_file_with(
        &plan,
        &bad_dest,
        &mut cache,
        Provenance::Public,
        |_, start, end| {
            let mut slice = full[start as usize..=end as usize].to_vec();
            slice[10] ^= 0xff;
            Ok(slice)
        },
    )
    .unwrap_err();
    assert!(matches!(
        err,
        XetError::ChunkDigestMismatch { chunk_index: 0, .. }
    ));
    assert!(!bad_dest.exists());
    assert_eq!(cache.total_bytes(), 0);

    // 2) Clean download populates both chunks in cache.
    let v1_dest = dir.path().join("v1.bin");
    let rep1 = reconstruct_xet_file_with(
        &plan,
        &v1_dest,
        &mut cache,
        Provenance::Public,
        |_, start, end| Ok(full[start as usize..=end as usize].to_vec()),
    )
    .unwrap();
    assert_eq!(rep1.fetched_chunks, 2);
    assert_eq!(rep1.reused_chunks, 0);
    assert_eq!(rep1.observed_sha256, full_sha);
    assert_eq!(std::fs::read(&v1_dest).unwrap(), full);

    // 3) Tamper with chunk 0 inside cache on disk: next download MUST detect
    //    tampering, evict it, re-fetch chunk 0 from network, and still reuse chunk 1!
    let chunk0_id = ContentId::from_xet_chunk_bytes(plan.chunks[0].sha256);
    let cached_chunk0_path = cache.path_for(&chunk0_id);
    let mut tampered = std::fs::read(&cached_chunk0_path).unwrap();
    tampered[0] ^= 0x55;
    std::fs::write(&cached_chunk0_path, tampered).unwrap();

    let v2_dest = dir.path().join("v2.bin");
    let rep2 = reconstruct_xet_file_with(
        &plan,
        &v2_dest,
        &mut cache,
        Provenance::Public,
        |_, start, end| Ok(full[start as usize..=end as usize].to_vec()),
    )
    .unwrap();
    assert_eq!(
        rep2.fetched_chunks, 1,
        "tampered chunk 0 must be re-fetched"
    );
    assert_eq!(
        rep2.reused_chunks, 1,
        "healthy chunk 1 must still be reused"
    );
    assert_eq!(std::fs::read(&v2_dest).unwrap(), full);

    // 4) Existing destination is never overwritten.
    let conflict = reconstruct_xet_file_with(
        &plan,
        &v2_dest,
        &mut cache,
        Provenance::Public,
        |_, start, end| Ok(full[start as usize..=end as usize].to_vec()),
    )
    .unwrap_err();
    assert!(matches!(conflict, XetError::DestinationExists(_)));
}

#[test]
fn xet_version_update_reuses_shared_chunks_and_beats_full_pinned_http_redownload() {
    let dir = tempfile::tempdir().unwrap();
    let mut cache = ContentCache::open(
        &dir.path().join("cache"),
        CacheConfig::new(128 * 1024 * 1024, 16 * 1024 * 1024),
    )
    .unwrap();

    // 16 MiB model file = 256 chunks × 64 KiB.
    // Model v2 keeps 85% of chunks identical to v1 (218 shared chunks) and updates 38 chunks (15%).
    let chunk_size = 64 * 1024usize;
    let total_chunks = 256usize;
    let shared_chunks = 218usize;
    let total_bytes = chunk_size * total_chunks;

    let mut v1_bytes = vec![0u8; total_bytes];
    for c in 0..total_chunks {
        let base = c * chunk_size;
        for (i, slot) in v1_bytes[base..base + chunk_size].iter_mut().enumerate() {
            *slot = ((c.wrapping_mul(37) ^ i.wrapping_mul(13)) & 0xff) as u8;
        }
    }
    let mut v2_bytes = v1_bytes.clone();
    for c in shared_chunks..total_chunks {
        let base = c * chunk_size;
        for (i, slot) in v2_bytes[base..base + chunk_size].iter_mut().enumerate() {
            *slot = ((c.wrapping_mul(91) ^ i.wrapping_mul(7) ^ 0xa5) & 0xff) as u8;
        }
    }
    let v1_sha = sha256_hex(&v1_bytes);
    let v2_sha = sha256_hex(&v2_bytes);

    let chunk_ranges: Vec<(usize, usize)> = (0..total_chunks)
        .map(|c| (c * chunk_size, chunk_size))
        .collect();

    // Realistic 16 MiB/s shaped hub server so network transfer time vs local chunk reuse is measurable.
    let rate_bps = Some(16 * 1024 * 1024u64);
    let srv_v1 = spawn_range_server(v1_bytes.clone(), rate_bps);
    let srv_v2_xet = spawn_range_server(v2_bytes.clone(), rate_bps);
    let srv_v2_http = spawn_range_server(v2_bytes.clone(), rate_bps);

    // 1) Initial v1 download via Xet populates fetchpath-cache chunks.
    let plan_v1 = parse_xet_reconstruction(
        &build_xet_json(&srv_v1.url, &v1_bytes, &chunk_ranges, Some(&v1_sha)),
        None,
        None,
    )
    .unwrap();
    let v1_dest = dir.path().join("model-v1.safetensors");
    let rep_v1 =
        reconstruct_xet_file_http(&plan_v1, &v1_dest, &mut cache, Provenance::Public).unwrap();
    assert_eq!(rep_v1.observed_sha256, v1_sha);
    assert_eq!(rep_v1.fetched_chunks, total_chunks);
    assert_eq!(rep_v1.reused_chunks, 0);

    // 2) Paired comparison on v2 update:
    //    (A) Xet chunk-dedup reconstruction reusing shared chunks from fetchpath-cache
    let plan_v2 = parse_xet_reconstruction(
        &build_xet_json(&srv_v2_xet.url, &v2_bytes, &chunk_ranges, Some(&v2_sha)),
        None,
        None,
    )
    .unwrap();
    let v2_xet_dest = dir.path().join("model-v2-xet.safetensors");
    let rep_v2_xet =
        reconstruct_xet_file_http(&plan_v2, &v2_xet_dest, &mut cache, Provenance::Public).unwrap();

    //    (B) Full pinned HTTP re-download of v2 over the same 16 MiB/s shaped server
    let http_started = Instant::now();
    let mut http_buf = Vec::with_capacity(total_bytes);
    fetchpath_http::fetch_single_request::<std::io::Error, _, _, _>(
        &srv_v2_http.url,
        &fetchpath_http::RequestContext::default(),
        64 * 1024,
        None,
        Duration::from_secs(30),
        |_| {},
        |chunk| {
            http_buf.extend_from_slice(chunk);
            Ok(())
        },
        || false,
    )
    .unwrap();
    let http_sha = sha256_hex(&http_buf);
    let http_elapsed_ms = http_started.elapsed().as_millis() as u64;

    assert_eq!(rep_v2_xet.observed_sha256, v2_sha);
    assert_eq!(http_sha, v2_sha);
    assert_eq!(rep_v2_xet.reused_chunks, shared_chunks);
    assert_eq!(rep_v2_xet.fetched_chunks, total_chunks - shared_chunks);
    assert_eq!(rep_v2_xet.reused_bytes, (shared_chunks * chunk_size) as u64);
    assert_eq!(
        rep_v2_xet.fetched_bytes,
        ((total_chunks - shared_chunks) * chunk_size) as u64
    );
    assert_eq!(
        srv_v2_xet.bytes_sent.load(Ordering::Relaxed),
        rep_v2_xet.fetched_bytes
    );
    assert_eq!(
        srv_v2_xet.requests.load(Ordering::Relaxed),
        1,
        "38 contiguous missing chunks (2.375 MiB <= 4 MiB) should coalesce into 1 Range request"
    );
    assert_eq!(
        srv_v2_http.bytes_sent.load(Ordering::Relaxed),
        total_bytes as u64
    );
    assert!(
        rep_v2_xet.elapsed_ms < http_elapsed_ms,
        "Xet v2 update ({} ms, {} fetched bytes) must beat full pinned HTTP ({} ms, {} bytes)",
        rep_v2_xet.elapsed_ms,
        rep_v2_xet.fetched_bytes,
        http_elapsed_ms,
        total_bytes
    );
    eprintln!(
        "FP-155 paired 16 MiB v1->v2 update (85% shared, 16 MiB/s shaped): Xet={} ms (fetched={} B, reused={} B, range_reqs={}) vs PinnedHTTP={} ms (fetched={} B)",
        rep_v2_xet.elapsed_ms,
        rep_v2_xet.fetched_bytes,
        rep_v2_xet.reused_bytes,
        rep_v2_xet.range_requests,
        http_elapsed_ms,
        total_bytes
    );
}
