//! Hugging Face Xet chunk-deduplication reconstruction and verified local chunk
//! reuse through `fetchpath-cache` (FP-155).
//!
//! Design & honesty invariants:
//! - Every reused chunk from `fetchpath-cache` is re-verified against its
//!   declared SHA-256 before a single byte is written to staging. Tampered
//!   cache entries are evicted and transparently re-fetched.
//! - Every fetched chunk is verified against its declared SHA-256 before being
//!   written to staging or inserted into `fetchpath-cache`.
//! - When whole-file `expected_file_sha256` is supplied, the reconstructed file
//!   must also match it before create-only publication (`hard_link` + unlink).
//! - Local chunk reuse is reported separately (`reused_bytes`, `reused_chunks`)
//!   from network bytes transferred (`fetched_bytes`, `fetched_chunks`): reuse
//!   is never reported as network throughput, and locally verified digests are
//!   never presented as publisher authenticity.
//! - Whenever Xet metadata or endpoints are absent or unavailable, callers
//!   receive `XetAvailability::FallbackPinnedHttp` and fall back cleanly to
//!   pinned commit HTTP downloads.

use crate::{HOST, RepoFile, RepoRef, encode};
use fetchpath_cache::{
    Acquired, CachedVerification, ContentCache, ContentId, Provenance, TrustedCheck,
};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// Upper bound for Xet reconstruction metadata JSON (8 MiB).
pub const MAX_XET_METADATA_BYTES: usize = 8 * 1024 * 1024;
/// Upper bound for chunks in a single reconstructed file.
pub const MAX_XET_CHUNKS_PER_FILE: usize = 65_536;
/// Upper bound for a single chunk payload (16 MiB).
pub const MAX_XET_CHUNK_BYTES: u64 = 16 * 1024 * 1024;
/// Maximum contiguous byte span coalesced into a single xorb HTTP Range request.
const MAX_COALESCED_RANGE_BYTES: u64 = 4 * 1024 * 1024;

static STAGING_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct XetChunkSpec {
    pub sha256: [u8; 32],
    pub size: u64,
    /// Fetch URL for the backing xorb object. Redacted if ever formatted in errors.
    pub url: String,
    /// Inclusive start byte within the backing xorb URL.
    pub range_start: u64,
    /// Inclusive end byte within the backing xorb URL.
    pub range_end: u64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct XetReconstruction {
    pub file_hash: String,
    pub total_bytes: u64,
    pub expected_file_sha256: Option<String>,
    pub chunks: Vec<XetChunkSpec>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum XetAvailability {
    Ready(XetReconstruction),
    FallbackPinnedHttp { reason: String },
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct XetTransferReport {
    pub destination: PathBuf,
    pub total_bytes: u64,
    pub observed_sha256: String,
    pub total_chunks: usize,
    pub reused_chunks: usize,
    pub reused_bytes: u64,
    pub fetched_chunks: usize,
    pub fetched_bytes: u64,
    pub range_requests: usize,
    pub elapsed_ms: u64,
}

#[derive(Debug)]
pub enum XetError {
    MalformedMetadata(String),
    DestinationExists(PathBuf),
    Transport(String),
    ChunkDigestMismatch {
        chunk_index: usize,
        expected: String,
        observed: String,
    },
    FileDigestMismatch {
        expected: String,
        observed: String,
    },
    Storage(io::Error),
}

impl fmt::Display for XetError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MalformedMetadata(detail) => write!(f, "xet.malformed_metadata: {detail}"),
            Self::DestinationExists(path) => {
                write!(
                    f,
                    "storage.destination_conflict: {} already exists",
                    path.display()
                )
            }
            Self::Transport(detail) => write!(f, "source.transfer_failed: {detail}"),
            Self::ChunkDigestMismatch {
                chunk_index,
                expected,
                observed,
            } => write!(
                f,
                "integrity.checksum_mismatch: Xet chunk {chunk_index} expected sha256 {expected}, received {observed}"
            ),
            Self::FileDigestMismatch { expected, observed } => write!(
                f,
                "integrity.checksum_mismatch: reconstructed Xet file expected sha256 {expected}, received {observed}"
            ),
            Self::Storage(err) => write!(f, "storage.failed: {err}"),
        }
    }
}

impl std::error::Error for XetError {}

#[derive(Deserialize)]
struct RawTokenResponse {
    #[serde(alias = "casUrl")]
    cas_url: String,
    #[serde(alias = "accessToken")]
    access_token: String,
}

#[derive(Deserialize)]
struct RawReconstruction {
    #[serde(default)]
    file_hash: Option<String>,
    #[serde(default)]
    expected_sha256: Option<String>,
    #[serde(default)]
    terms: Vec<RawTerm>,
    #[serde(default)]
    fetch_info: HashMap<String, Vec<RawFetchInfo>>,
}

#[derive(Deserialize)]
struct RawTerm {
    hash: String,
    unpacked_length: u64,
    #[serde(default)]
    chunks: Vec<RawChunk>,
}

#[derive(Deserialize)]
struct RawChunk {
    sha256: String,
    size: u64,
    byte_offset: u64,
}

#[derive(Deserialize)]
struct RawFetchInfo {
    url: String,
    url_range: RawByteRange,
}

#[derive(Deserialize)]
struct RawByteRange {
    start: u64,
    end: u64,
}

fn decode_hex32(text: &str) -> Option<[u8; 32]> {
    let trimmed = text.trim();
    if trimmed.len() != 64 {
        return None;
    }
    let bytes = trimmed.as_bytes();
    let mut out = [0u8; 32];
    for (idx, slot) in out.iter_mut().enumerate() {
        let hi = (bytes[idx * 2] as char).to_digit(16)?;
        let lo = (bytes[idx * 2 + 1] as char).to_digit(16)?;
        *slot = ((hi << 4) | lo) as u8;
    }
    Some(out)
}

fn hex_string(bytes: &[u8; 32]) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(64);
    for b in bytes {
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

fn is_safe_http_url(raw: &str) -> bool {
    if !(raw.starts_with("http://") || raw.starts_with("https://")) {
        return false;
    }
    let Some((_, rest)) = raw.split_once("://") else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    !authority.is_empty() && !authority.contains('@') && !raw.chars().any(char::is_control)
}

/// Parses and validates Xet reconstruction metadata JSON under strict bounds.
pub fn parse_xet_reconstruction(
    json: &[u8],
    fallback_file_hash: Option<&str>,
    fallback_expected_sha256: Option<&str>,
) -> Result<XetReconstruction, XetError> {
    if json.len() > MAX_XET_METADATA_BYTES {
        return Err(XetError::MalformedMetadata(format!(
            "reconstruction metadata ({} bytes) exceeds {} byte limit",
            json.len(),
            MAX_XET_METADATA_BYTES
        )));
    }
    let raw: RawReconstruction =
        serde_json::from_slice(json).map_err(|err| XetError::MalformedMetadata(err.to_string()))?;

    let file_hash_raw = raw
        .file_hash
        .as_deref()
        .or(fallback_file_hash)
        .ok_or_else(|| XetError::MalformedMetadata("missing file_hash".into()))?;
    let file_hash_bytes = decode_hex32(file_hash_raw)
        .ok_or_else(|| XetError::MalformedMetadata("file_hash is not 64 hex characters".into()))?;
    let file_hash = hex_string(&file_hash_bytes);

    let expected_file_sha256 = match raw.expected_sha256.as_deref().or(fallback_expected_sha256) {
        Some(hex) => {
            let decoded = decode_hex32(hex).ok_or_else(|| {
                XetError::MalformedMetadata("expected_sha256 is not 64 hex characters".into())
            })?;
            Some(hex_string(&decoded))
        }
        None => None,
    };

    if raw.terms.is_empty() {
        return Err(XetError::MalformedMetadata(
            "reconstruction contains no terms".into(),
        ));
    }

    let mut chunks = Vec::new();
    let mut total_bytes: u64 = 0;

    for term in raw.terms {
        let entries = raw.fetch_info.get(&term.hash).ok_or_else(|| {
            XetError::MalformedMetadata(format!("missing fetch_info for xorb {}", term.hash))
        })?;
        if entries.is_empty() {
            return Err(XetError::MalformedMetadata(format!(
                "empty fetch_info list for xorb {}",
                term.hash
            )));
        }
        if term.chunks.is_empty() {
            return Err(XetError::MalformedMetadata(format!(
                "xorb term {} carries no verifiable chunk digests",
                term.hash
            )));
        }
        let mut term_sum: u64 = 0;
        for chunk in term.chunks {
            if chunks.len() >= MAX_XET_CHUNKS_PER_FILE {
                return Err(XetError::MalformedMetadata(format!(
                    "chunk count exceeds {MAX_XET_CHUNKS_PER_FILE}"
                )));
            }
            if chunk.size == 0 || chunk.size > MAX_XET_CHUNK_BYTES {
                return Err(XetError::MalformedMetadata(format!(
                    "chunk size {} out of bounds (1..={MAX_XET_CHUNK_BYTES})",
                    chunk.size
                )));
            }
            let sha256 = decode_hex32(&chunk.sha256).ok_or_else(|| {
                XetError::MalformedMetadata("chunk sha256 is not 64 hex characters".into())
            })?;
            let range_start = chunk.byte_offset;
            let range_end = chunk
                .byte_offset
                .checked_add(chunk.size - 1)
                .ok_or_else(|| XetError::MalformedMetadata("chunk byte range overflow".into()))?;
            let fetch_entry = entries
                .iter()
                .find(|info| range_start >= info.url_range.start && range_end <= info.url_range.end)
                .ok_or_else(|| {
                    XetError::MalformedMetadata(format!(
                        "chunk byte range {range_start}..={range_end} outside fetch_info bounds"
                    ))
                })?;
            if !is_safe_http_url(&fetch_entry.url) {
                return Err(XetError::MalformedMetadata(
                    "xorb fetch URL must be a safe http:// or https:// address without userinfo"
                        .into(),
                ));
            }
            term_sum = term_sum
                .checked_add(chunk.size)
                .ok_or_else(|| XetError::MalformedMetadata("term byte length overflow".into()))?;
            total_bytes = total_bytes
                .checked_add(chunk.size)
                .ok_or_else(|| XetError::MalformedMetadata("total file size overflow".into()))?;
            chunks.push(XetChunkSpec {
                sha256,
                size: chunk.size,
                url: fetch_entry.url.clone(),
                range_start,
                range_end,
            });
        }
        if term_sum != term.unpacked_length {
            return Err(XetError::MalformedMetadata(format!(
                "term chunk sum ({term_sum}) does not match unpacked_length ({})",
                term.unpacked_length
            )));
        }
    }

    Ok(XetReconstruction {
        file_hash,
        total_bytes,
        expected_file_sha256,
        chunks,
    })
}

/// Resolves Hugging Face Xet reconstruction metadata for a pinned repository
/// file, returning `XetAvailability::FallbackPinnedHttp` whenever Xet metadata
/// or CAS reconstruction is unavailable.
pub fn resolve_xet_reconstruction_with<F>(
    reference: &RepoRef,
    commit: &str,
    file: &RepoFile,
    mut fetch_json: F,
) -> XetAvailability
where
    F: FnMut(&str, Option<&str>) -> Result<(u32, Vec<u8>), String>,
{
    let Some(xet_hash) = file.xet_hash.as_deref() else {
        return XetAvailability::FallbackPinnedHttp {
            reason: "file listing contains no Xet hash metadata".into(),
        };
    };
    let token_url = format!(
        "{HOST}/api/{}/{}/xet-read-token/{}",
        reference.kind.api(),
        reference.repo,
        encode(commit)
    );
    let (token_status, token_body) = match fetch_json(&token_url, None) {
        Ok(reply) => reply,
        Err(err) => {
            return XetAvailability::FallbackPinnedHttp {
                reason: format!("xet-read-token unavailable: {err}"),
            };
        }
    };
    if token_status != 200 {
        return XetAvailability::FallbackPinnedHttp {
            reason: format!("xet-read-token returned HTTP {token_status}"),
        };
    }
    let token: RawTokenResponse = match serde_json::from_slice(&token_body) {
        Ok(parsed) => parsed,
        Err(err) => {
            return XetAvailability::FallbackPinnedHttp {
                reason: format!("xet-read-token malformed: {err}"),
            };
        }
    };
    if !is_safe_http_url(&token.cas_url) || token.access_token.trim().is_empty() {
        return XetAvailability::FallbackPinnedHttp {
            reason: "xet-read-token returned unusable cas_url or empty token".into(),
        };
    }
    let recon_url = format!(
        "{}/v1/reconstructions/{xet_hash}",
        token.cas_url.trim_end_matches('/')
    );
    let (recon_status, recon_body) = match fetch_json(&recon_url, Some(token.access_token.trim())) {
        Ok(reply) => reply,
        Err(err) => {
            return XetAvailability::FallbackPinnedHttp {
                reason: format!("xet reconstruction endpoint unavailable: {err}"),
            };
        }
    };
    if recon_status != 200 {
        return XetAvailability::FallbackPinnedHttp {
            reason: format!("xet reconstruction returned HTTP {recon_status}"),
        };
    }
    match parse_xet_reconstruction(&recon_body, Some(xet_hash), file.sha256.as_deref()) {
        Ok(plan) => XetAvailability::Ready(plan),
        Err(err) => XetAvailability::FallbackPinnedHttp {
            reason: format!("xet reconstruction fell back to pinned HTTP ({err})"),
        },
    }
}

fn parse_http_status(header_line: &[u8]) -> Option<u32> {
    let text = std::str::from_utf8(header_line).ok()?;
    let rest = text.strip_prefix("HTTP/")?;
    let mut parts = rest.split_ascii_whitespace();
    let _version = parts.next()?;
    parts.next()?.parse::<u32>().ok()
}

/// Resolves Xet reconstruction metadata over the network via `fetchpath-http`.
pub fn resolve_xet_reconstruction(
    reference: &RepoRef,
    commit: &str,
    file: &RepoFile,
) -> XetAvailability {
    resolve_xet_reconstruction_cancellable(reference, commit, file, || false)
}

/// Resolves Xet metadata while polling for cancellation on each request.
pub fn resolve_xet_reconstruction_cancellable(
    reference: &RepoRef,
    commit: &str,
    file: &RepoFile,
    cancelled: impl Fn() -> bool,
) -> XetAvailability {
    resolve_xet_reconstruction_with(reference, commit, file, |url, bearer| {
        let context = match bearer {
            Some(token) => fetchpath_http::RequestContext {
                custom_headers: vec![("Authorization".into(), format!("Bearer {token}"))],
                ..fetchpath_http::RequestContext::default()
            },
            None => fetchpath_http::RequestContext::default(),
        };
        fetch_metadata(
            url,
            &context,
            MAX_XET_METADATA_BYTES,
            Duration::from_secs(20),
            &cancelled,
        )
    })
}

pub(crate) fn fetch_metadata(
    url: &str,
    context: &fetchpath_http::RequestContext,
    limit: usize,
    timeout: Duration,
    cancelled: impl Fn() -> bool,
) -> Result<(u32, Vec<u8>), String> {
    if cancelled() {
        return Err("Hub metadata request cancelled".into());
    }
    let mut status = 0;
    let mut body = Vec::new();
    fetchpath_http::fetch_single_request(
        url,
        context,
        64 * 1024,
        None,
        timeout,
        |header| {
            if let Some(code) = parse_http_status(header) {
                status = code;
            }
        },
        |bytes| {
            if body.len().saturating_add(bytes.len()) > limit {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "Hub metadata exceeded size limit",
                ));
            }
            body.extend_from_slice(bytes);
            Ok(())
        },
        cancelled,
    )
    .map_err(|err| format!("{err:?}"))?;
    Ok((status, body))
}

struct ChunkDigestCheck {
    expected: [u8; 32],
    expected_len: u64,
}

impl TrustedCheck for ChunkDigestCheck {
    fn verify(&self, path: &Path) -> io::Result<bool> {
        let meta = fs::metadata(path)?;
        if meta.len() != self.expected_len {
            return Ok(false);
        }
        let mut file = File::open(path)?;
        let mut hasher = Sha256::new();
        let mut buf = [0u8; 64 * 1024];
        loop {
            let n = file.read(&mut buf)?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
        }
        let digest: [u8; 32] = hasher.finalize().into();
        Ok(digest == self.expected)
    }
}

struct StagingGuard<'a> {
    path: &'a Path,
    keep: bool,
}

impl StagingGuard<'_> {
    fn preserve(mut self) {
        self.keep = true;
    }
}

impl Drop for StagingGuard<'_> {
    fn drop(&mut self) {
        if !self.keep {
            let _ = fs::remove_file(self.path);
        }
    }
}

fn staging_path_for(destination: &Path) -> Result<PathBuf, XetError> {
    let parent = destination.parent().ok_or_else(|| {
        XetError::Storage(io::Error::new(
            io::ErrorKind::InvalidInput,
            "destination has no parent directory",
        ))
    })?;
    let name = destination
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| {
            XetError::Storage(io::Error::new(
                io::ErrorKind::InvalidInput,
                "destination needs a valid file name",
            ))
        })?;
    let seq = STAGING_SEQ.fetch_add(1, Ordering::Relaxed);
    Ok(parent.join(format!(
        ".fetchpath-xet-{name}-{}-{seq}.part",
        std::process::id()
    )))
}

/// Reconstructs a file from a validated [`XetReconstruction`] plan, reusing
/// verified chunks from `cache`, coalescing missing contiguous xorb byte ranges
/// into bounded range requests, verifying every chunk and whole-file SHA-256,
/// and publishing create-only to `destination`.
pub fn reconstruct_xet_file_with<F>(
    plan: &XetReconstruction,
    destination: &Path,
    cache: &mut ContentCache,
    provenance: Provenance,
    fetch_range: F,
) -> Result<XetTransferReport, XetError>
where
    F: FnMut(&str, u64, u64) -> Result<Vec<u8>, String>,
{
    if destination.exists() {
        return Err(XetError::DestinationExists(destination.to_path_buf()));
    }
    let staging = staging_path_for(destination)?;
    let mut report =
        reconstruct_xet_staging_with(plan, &staging, cache, provenance, fetch_range, |_| Ok(()))?;
    let _staging_guard = StagingGuard {
        path: &staging,
        keep: false,
    };
    // Create-only publication fence: hard_link never overwrites a destination.
    match fs::hard_link(&staging, destination) {
        Ok(()) => {}
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
            return Err(XetError::DestinationExists(destination.to_path_buf()));
        }
        Err(err) => return Err(XetError::Storage(err)),
    }
    report.destination = destination.to_path_buf();
    Ok(report)
}

/// Reconstructs verified bytes into a caller-owned staging path, without
/// publishing. The path must be absent. The progress callback may stop the
/// transfer between chunks. On failure the partial staging file is discarded.
pub fn reconstruct_xet_staging_with<F>(
    plan: &XetReconstruction,
    staging: &Path,
    cache: &mut ContentCache,
    provenance: Provenance,
    fetch_range: F,
    on_progress: impl FnMut(u64) -> io::Result<()>,
) -> Result<XetTransferReport, XetError>
where
    F: FnMut(&str, u64, u64) -> Result<Vec<u8>, String>,
{
    // One index fsync per file instead of one per chunk; flushed on every exit.
    cache.begin_deferred_index();
    let result = reconstruct_chunks(plan, staging, cache, provenance, fetch_range, on_progress);
    // The index is rebuildable from the store.
    let _ = cache.flush_index();
    result
}

fn reconstruct_chunks<F>(
    plan: &XetReconstruction,
    staging_path: &Path,
    cache: &mut ContentCache,
    provenance: Provenance,
    mut fetch_range: F,
    mut on_progress: impl FnMut(u64) -> io::Result<()>,
) -> Result<XetTransferReport, XetError>
where
    F: FnMut(&str, u64, u64) -> Result<Vec<u8>, String>,
{
    let started = Instant::now();
    if let Some(parent) = staging_path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent).map_err(XetError::Storage)?;
    }

    // Drop the open file before the guard attempts removal on Windows.
    let staging_guard;
    let mut staging = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(staging_path)
        .map_err(XetError::Storage)?;
    staging_guard = StagingGuard {
        path: staging_path,
        keep: false,
    };
    on_progress(0).map_err(XetError::Storage)?;

    let mut file_hasher = Sha256::new();
    let mut written_bytes: u64 = 0;
    let mut reused_chunks: usize = 0;
    let mut reused_bytes: u64 = 0;
    let mut fetched_chunks: usize = 0;
    let mut fetched_bytes: u64 = 0;
    let mut range_requests: usize = 0;

    // First classify each chunk as cache hit vs miss without holding locks across I/O.
    // To preserve sequential writes and coalesce adjacent missing ranges, walk in order.
    let mut idx = 0usize;
    let mut copy_buf = vec![0u8; 64 * 1024];
    while idx < plan.chunks.len() {
        let chunk = &plan.chunks[idx];
        let id = ContentId::from_xet_chunk_bytes(chunk.sha256);
        let check = ChunkDigestCheck {
            expected: chunk.sha256,
            expected_len: chunk.size,
        };
        match cache
            .acquire_verified(&id, &check)
            .map_err(XetError::Storage)?
        {
            Acquired::Hit(cached_path) => {
                let mut src = File::open(&cached_path).map_err(XetError::Storage)?;
                let mut copied: u64 = 0;
                loop {
                    let n = src.read(&mut copy_buf).map_err(XetError::Storage)?;
                    if n == 0 {
                        break;
                    }
                    staging
                        .write_all(&copy_buf[..n])
                        .map_err(XetError::Storage)?;
                    file_hasher.update(&copy_buf[..n]);
                    copied += n as u64;
                }
                cache.release(&id);
                if copied != chunk.size {
                    return Err(XetError::Storage(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "cached Xet chunk changed size during read",
                    )));
                }
                written_bytes += copied;
                on_progress(written_bytes).map_err(XetError::Storage)?;
                reused_chunks += 1;
                reused_bytes += copied;
                idx += 1;
            }
            Acquired::Miss | Acquired::FailedCheck => {
                // Coalesce consecutive missing chunks that live contiguously in the
                // same backing xorb URL up to MAX_COALESCED_RANGE_BYTES.
                let batch_start = idx;
                let batch_url = chunk.url.as_str();
                let range_start = chunk.range_start;
                let mut range_end = chunk.range_end;
                let mut batch_end = idx + 1;

                while batch_end < plan.chunks.len() {
                    let next = &plan.chunks[batch_end];
                    if next.url != batch_url || next.range_start != range_end + 1 {
                        break;
                    }
                    let proposed_len = next.range_end - range_start + 1;
                    if proposed_len > MAX_COALESCED_RANGE_BYTES {
                        break;
                    }
                    let next_id = ContentId::from_xet_chunk_bytes(next.sha256);
                    if cache.lookup(&next_id).is_some() {
                        // Stop coalescing before a potential cache hit so we reuse it.
                        break;
                    }
                    range_end = next.range_end;
                    batch_end += 1;
                }

                let expected_span = (range_end - range_start + 1) as usize;
                let payload =
                    fetch_range(batch_url, range_start, range_end).map_err(XetError::Transport)?;
                range_requests += 1;
                if payload.len() != expected_span {
                    return Err(XetError::Transport(format!(
                        "xorb range {range_start}..={range_end} returned {} bytes, expected {expected_span}",
                        payload.len()
                    )));
                }

                let mut cursor = 0usize;
                for (offset_in_batch, spec) in
                    plan.chunks[batch_start..batch_end].iter().enumerate()
                {
                    let len = spec.size as usize;
                    let slice = &payload[cursor..cursor + len];
                    cursor += len;
                    let observed: [u8; 32] = Sha256::digest(slice).into();
                    if observed != spec.sha256 {
                        return Err(XetError::ChunkDigestMismatch {
                            chunk_index: batch_start + offset_in_batch,
                            expected: hex_string(&spec.sha256),
                            observed: hex_string(&observed),
                        });
                    }
                    staging.write_all(slice).map_err(XetError::Storage)?;
                    file_hasher.update(slice);
                    let chunk_id = ContentId::from_xet_chunk_bytes(spec.sha256);
                    let _ = cache.insert_bytes(
                        &chunk_id,
                        slice,
                        CachedVerification::PieceHashes,
                        provenance,
                    );
                    written_bytes += spec.size;
                    on_progress(written_bytes).map_err(XetError::Storage)?;
                    fetched_chunks += 1;
                    fetched_bytes += spec.size;
                }
                idx = batch_end;
            }
        }
    }

    if written_bytes != plan.total_bytes {
        return Err(XetError::Transport(format!(
            "reconstructed {written_bytes} bytes, expected {}",
            plan.total_bytes
        )));
    }

    let observed_bytes: [u8; 32] = file_hasher.finalize().into();
    let observed_sha256 = hex_string(&observed_bytes);
    if let Some(expected) = plan.expected_file_sha256.as_deref()
        && observed_sha256 != expected
    {
        return Err(XetError::FileDigestMismatch {
            expected: expected.to_owned(),
            observed: observed_sha256,
        });
    }

    staging.sync_all().map_err(XetError::Storage)?;
    staging_guard.preserve();

    Ok(XetTransferReport {
        destination: staging_path.to_path_buf(),
        total_bytes: written_bytes,
        observed_sha256,
        total_chunks: plan.chunks.len(),
        reused_chunks,
        reused_bytes,
        fetched_chunks,
        fetched_bytes,
        range_requests,
        elapsed_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
    })
}

/// Reconstructs a Xet file over real HTTP(S) range requests using `fetchpath-http`.
pub fn reconstruct_xet_file_http(
    plan: &XetReconstruction,
    destination: &Path,
    cache: &mut ContentCache,
    provenance: Provenance,
) -> Result<XetTransferReport, XetError> {
    reconstruct_xet_file_with(
        plan,
        destination,
        cache,
        provenance,
        |url, range_start, range_end| {
            let range_len = range_end - range_start + 1;
            let expected_len = range_len as usize;
            let context = fetchpath_http::RequestContext::default();
            let mut status: u32 = 0;
            let mut body = Vec::with_capacity(expected_len);
            fetchpath_http::fetch_single_request(
                url,
                &context,
                64 * 1024,
                Some((range_start, range_len)),
                Duration::from_secs(30),
                |hdr| {
                    if let Some(code) = parse_http_status(hdr) {
                        status = code;
                    }
                },
                |bytes| {
                    if body.len().saturating_add(bytes.len()) > expected_len {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "xorb range response exceeded requested span",
                        ));
                    }
                    body.extend_from_slice(bytes);
                    Ok(())
                },
                || false,
            )
            .map_err(|err| format!("{err:?}"))?;
            if status != 206 {
                return Err(format!(
                    "xorb range request expected HTTP 206, got {status}"
                ));
            }
            Ok(body)
        },
    )
}
