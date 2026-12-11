//! Hugging Face Xet live CAS reconstruction, binary xorb decoding, and verified
//! local chunk reuse through `fetchpath-cache` (FP-161).
//!
//! Design & honesty invariants:
//! - Live Hub CAS reconstruction JSON (`terms` + `fetch_info`) is parsed under
//!   strict size and range bounds; a CAS-supplied SHA-256 never overrides the
//!   Hub listing's SHA-256.
//! - Every binary xorb range is decoded (`None`, `LZ4`, `ByteGrouping4LZ4`) and
//!   verified by Xet keyed-BLAKE3 (`DATA_KEY` chunk hashes + `INTERNAL_NODE_KEY`
//!   xorb Merkle root) before chunks are cached or used. Partial xorb slices
//!   defer caching until whole-file keyed-BLAKE3 `file_hash` and listing
//!   SHA-256 pass.
//! - Every reused xorb manifest and chunk from `fetchpath-cache` is re-verified
//!   against its Xet keyed-BLAKE3 hash before a single byte is written to
//!   staging. Tampered cache entries are evicted and transparently re-fetched.
//! - When whole-file `expected_file_sha256` is supplied by the Hub listing, the
//!   reconstructed file must match it before create-only publication
//!   (`hard_link` + unlink).
//! - Local chunk reuse is reported separately (`reused_bytes`, `reused_chunks`)
//!   from network bytes transferred (`fetched_bytes`, `fetched_chunks`).

use crate::xet_format::{
    compute_chunk_hash, compute_file_hash, compute_xorb_hash, decode_xorb_chunks,
    decode_xorb_manifest, encode_xorb_manifest, xet_hash_from_hex, xet_hash_to_hex,
};
use crate::{HOST, RepoFile, RepoRef, encode};
use fetchpath_cache::{
    Acquired, CachedVerification, ContentCache, ContentId, Provenance, TrustedCheck,
};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// Upper bound on concurrent xorb range fetches per file (FP-166).
pub const MAX_CONCURRENT_XORB_FETCHES: usize = 4;

/// Upper bound for Xet reconstruction metadata JSON (8 MiB).
pub const MAX_XET_METADATA_BYTES: usize = 8 * 1024 * 1024;
/// Upper bound for chunks in a single reconstructed file.
pub const MAX_XET_CHUNKS_PER_FILE: usize = 65_536;
/// Upper bound for a single uncompressed chunk payload (16 MiB).
pub const MAX_XET_CHUNK_BYTES: u64 = 16 * 1024 * 1024;
/// Upper bound for a single fetched xorb byte range (128 MiB).
pub const MAX_XORB_FETCH_BYTES: u64 = 128 * 1024 * 1024;
/// Upper bound for aggregate uncompressed bytes decoded from one xorb range (128 MiB).
pub const MAX_XORB_UNPACKED_BYTES: usize = 128 * 1024 * 1024;
/// Upper bound for deferred partial-xorb chunk bytes buffered awaiting whole-file verification.
const MAX_DEFERRED_CACHE_BYTES: usize = 64 * 1024 * 1024;
/// Upper bound for a stored xorb/file manifest on disk.
const MAX_MANIFEST_FILE_BYTES: u64 = 8 + (MAX_XET_CHUNKS_PER_FILE as u64) * 36;

static STAGING_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct XetTermSpec {
    /// 32-byte Xet xorb Merkle hash (`INTERNAL_NODE_KEY` tree root).
    pub xorb_hash: [u8; 32],
    /// Expected uncompressed byte length of chunks `chunk_start..chunk_end`.
    pub unpacked_length: u64,
    /// Start chunk index within the xorb (inclusive).
    pub chunk_start: usize,
    /// End chunk index within the xorb (exclusive).
    pub chunk_end: usize,
    /// Signed fetch URL for the backing xorb byte range.
    pub fetch_url: String,
    /// Start chunk index covered by `fetch_url` + `url_range` (inclusive).
    pub fetch_chunk_start: usize,
    /// End chunk index covered by `fetch_url` + `url_range` (exclusive).
    pub fetch_chunk_end: usize,
    /// Inclusive start byte offset in `fetch_url` (enforced by CDN signature).
    pub url_range_start: u64,
    /// Inclusive end byte offset in `fetch_url` (enforced by CDN signature).
    pub url_range_end: u64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct XetReconstruction {
    /// 32-byte Xet file hash (`FILE_HASH_KEY` over file Merkle root).
    pub file_hash: [u8; 32],
    /// Byte offset to skip at the start of the first term (usually 0).
    pub offset_into_first_range: u64,
    /// Total expected reconstructed file bytes.
    pub total_bytes: u64,
    /// Hub-listing-supplied SHA-256 (never overridden by CAS JSON).
    pub expected_file_sha256: Option<String>,
    /// Ordered xorb terms reconstructing the file.
    pub terms: Vec<XetTermSpec>,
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
    MalformedXorb(String),
    DestinationExists(PathBuf),
    Transport(String),
    FileHashMismatch { expected: String, observed: String },
    FileDigestMismatch { expected: String, observed: String },
    Storage(io::Error),
}

impl fmt::Display for XetError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MalformedMetadata(detail) => write!(f, "xet.malformed_metadata: {detail}"),
            Self::MalformedXorb(detail) => write!(f, "xet.malformed_xorb: {detail}"),
            Self::DestinationExists(path) => {
                write!(
                    f,
                    "storage.destination_conflict: {} already exists",
                    path.display()
                )
            }
            Self::Transport(detail) => write!(f, "source.transfer_failed: {detail}"),
            Self::FileHashMismatch { expected, observed } => write!(
                f,
                "integrity.checksum_mismatch: reconstructed Xet file expected xet hash {expected}, received {observed}"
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
    offset_into_first_range: u64,
    #[serde(default)]
    terms: Vec<RawTerm>,
    #[serde(default)]
    fetch_info: HashMap<String, Vec<RawFetchInfo>>,
}

#[derive(Deserialize)]
struct RawTerm {
    hash: String,
    unpacked_length: u64,
    range: RawChunkRange,
}

#[derive(Deserialize)]
struct RawChunkRange {
    start: u64,
    end: u64,
}

#[derive(Deserialize)]
struct RawFetchInfo {
    range: RawChunkRange,
    url: String,
    url_range: RawByteRange,
}

#[derive(Deserialize)]
struct RawByteRange {
    start: u64,
    end: u64,
}

fn decode_hex32_standard(text: &str) -> Option<[u8; 32]> {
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

fn standard_hex(bytes: &[u8; 32]) -> String {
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

/// Parses and validates a live Hub CAS Xet reconstruction response under strict
/// bounds.
///
/// `listing_file_hash` is the 64-hex Xet file hash from the pinned Hub tree
/// listing. `listing_expected_sha256` is the Hub listing's SHA-256 and is NEVER
/// overridden by anything inside the CAS response JSON.
pub fn parse_xet_reconstruction(
    json: &[u8],
    listing_file_hash: &str,
    listing_expected_sha256: Option<&str>,
) -> Result<XetReconstruction, XetError> {
    if json.len() > MAX_XET_METADATA_BYTES {
        return Err(XetError::MalformedMetadata(format!(
            "reconstruction metadata ({} bytes) exceeds {} byte limit",
            json.len(),
            MAX_XET_METADATA_BYTES
        )));
    }
    let file_hash = xet_hash_from_hex(listing_file_hash)
        .ok_or_else(|| XetError::MalformedMetadata("file_hash is not 64 hex characters".into()))?;

    let expected_file_sha256 = match listing_expected_sha256 {
        Some(hex) => {
            let decoded = decode_hex32_standard(hex).ok_or_else(|| {
                XetError::MalformedMetadata("expected_sha256 is not 64 hex characters".into())
            })?;
            Some(standard_hex(&decoded))
        }
        None => None,
    };

    let raw: RawReconstruction =
        serde_json::from_slice(json).map_err(|err| XetError::MalformedMetadata(err.to_string()))?;

    if raw.terms.is_empty() {
        return Err(XetError::MalformedMetadata(
            "reconstruction contains no terms".into(),
        ));
    }

    let mut terms = Vec::with_capacity(raw.terms.len());
    let mut total_chunks: usize = 0;
    let mut unpacked_total: u64 = 0;

    for term in raw.terms {
        let xorb_hash = xet_hash_from_hex(&term.hash).ok_or_else(|| {
            XetError::MalformedMetadata(format!("xorb hash '{}' is not 64 hex chars", term.hash))
        })?;
        if term.unpacked_length == 0 {
            return Err(XetError::MalformedMetadata(
                "term unpacked_length must be non-zero".into(),
            ));
        }
        if term.range.start >= term.range.end {
            return Err(XetError::MalformedMetadata(format!(
                "invalid term chunk range {}..{}",
                term.range.start, term.range.end
            )));
        }
        let chunk_start = usize::try_from(term.range.start)
            .map_err(|_| XetError::MalformedMetadata("term chunk start overflow".into()))?;
        let chunk_end = usize::try_from(term.range.end)
            .map_err(|_| XetError::MalformedMetadata("term chunk end overflow".into()))?;
        let term_chunks = chunk_end - chunk_start;
        total_chunks = total_chunks
            .checked_add(term_chunks)
            .ok_or_else(|| XetError::MalformedMetadata("total chunk count overflow".into()))?;
        if total_chunks > MAX_XET_CHUNKS_PER_FILE {
            return Err(XetError::MalformedMetadata(format!(
                "chunk count {total_chunks} exceeds {MAX_XET_CHUNKS_PER_FILE}"
            )));
        }

        let entries = raw.fetch_info.get(&term.hash).ok_or_else(|| {
            XetError::MalformedMetadata(format!("missing fetch_info for xorb {}", term.hash))
        })?;
        if entries.is_empty() {
            return Err(XetError::MalformedMetadata(format!(
                "empty fetch_info list for xorb {}",
                term.hash
            )));
        }

        let fetch_entry = entries
            .iter()
            .find(|info| {
                info.range.start <= term.range.start
                    && term.range.end <= info.range.end
                    && info.range.start < info.range.end
            })
            .ok_or_else(|| {
                XetError::MalformedMetadata(format!(
                    "no fetch_info entry covers chunk range {}..{} for xorb {}",
                    term.range.start, term.range.end, term.hash
                ))
            })?;

        if !is_safe_http_url(&fetch_entry.url) {
            return Err(XetError::MalformedMetadata(
                "xorb fetch URL must be a safe http:// or https:// address without userinfo".into(),
            ));
        }
        if fetch_entry.url_range.start > fetch_entry.url_range.end {
            return Err(XetError::MalformedMetadata(
                "fetch_info url_range start > end".into(),
            ));
        }
        let span = fetch_entry
            .url_range
            .end
            .checked_sub(fetch_entry.url_range.start)
            .and_then(|d| d.checked_add(1))
            .ok_or_else(|| XetError::MalformedMetadata("fetch_info url_range overflow".into()))?;
        if span > MAX_XORB_FETCH_BYTES {
            return Err(XetError::MalformedMetadata(format!(
                "fetch_info byte range ({span} bytes) exceeds {MAX_XORB_FETCH_BYTES} byte limit"
            )));
        }

        let fetch_chunk_start = usize::try_from(fetch_entry.range.start)
            .map_err(|_| XetError::MalformedMetadata("fetch_info chunk start overflow".into()))?;
        let fetch_chunk_end = usize::try_from(fetch_entry.range.end)
            .map_err(|_| XetError::MalformedMetadata("fetch_info chunk end overflow".into()))?;
        if fetch_chunk_end - fetch_chunk_start > MAX_XET_CHUNKS_PER_FILE {
            return Err(XetError::MalformedMetadata(
                "fetch_info chunk range exceeds per-file limit".into(),
            ));
        }

        unpacked_total = unpacked_total
            .checked_add(term.unpacked_length)
            .ok_or_else(|| XetError::MalformedMetadata("total file size overflow".into()))?;

        terms.push(XetTermSpec {
            xorb_hash,
            unpacked_length: term.unpacked_length,
            chunk_start,
            chunk_end,
            fetch_url: fetch_entry.url.clone(),
            fetch_chunk_start,
            fetch_chunk_end,
            url_range_start: fetch_entry.url_range.start,
            url_range_end: fetch_entry.url_range.end,
        });
    }

    if raw.offset_into_first_range != 0 {
        return Err(XetError::MalformedMetadata(format!(
            "non-zero offset_into_first_range ({}) is unsupported for whole-file reconstruction",
            raw.offset_into_first_range
        )));
    }
    let total_bytes = unpacked_total;

    Ok(XetReconstruction {
        file_hash,
        offset_into_first_range: 0,
        total_bytes,
        expected_file_sha256,
        terms,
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
    let Some(parsed_xet_hash) = xet_hash_from_hex(xet_hash) else {
        return XetAvailability::FallbackPinnedHttp {
            reason: "file listing contains malformed Xet hash metadata".into(),
        };
    };
    let normalized_xet_hash = xet_hash_to_hex(&parsed_xet_hash);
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
        "{}/v1/reconstructions/{normalized_xet_hash}",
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
    match parse_xet_reconstruction(&recon_body, &normalized_xet_hash, file.sha256.as_deref()) {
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

struct ChunkBlake3Check {
    expected: [u8; 32],
    expected_len: u64,
}

impl TrustedCheck for ChunkBlake3Check {
    fn verify(&self, path: &Path) -> io::Result<bool> {
        let meta = fs::metadata(path)?;
        if meta.len() != self.expected_len {
            return Ok(false);
        }
        let mut file = File::open(path)?;
        let mut hasher = blake3::Hasher::new_keyed(&crate::xet_format::DATA_KEY);
        let mut buf = [0u8; 64 * 1024];
        loop {
            let n = file.read(&mut buf)?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
        }
        let digest: [u8; 32] = *hasher.finalize().as_bytes();
        Ok(digest == self.expected)
    }
}

struct XorbManifestCheck {
    expected_xorb_hash: [u8; 32],
}

impl TrustedCheck for XorbManifestCheck {
    fn verify(&self, path: &Path) -> io::Result<bool> {
        if fs::metadata(path)?.len() > MAX_MANIFEST_FILE_BYTES {
            return Ok(false);
        }
        let bytes = fs::read(path)?;
        let Some(entries) = decode_xorb_manifest(&bytes, MAX_XET_CHUNKS_PER_FILE) else {
            return Ok(false);
        };
        Ok(compute_xorb_hash(&entries) == self.expected_xorb_hash)
    }
}

struct FileManifestCheck {
    expected_file_hash: [u8; 32],
}

impl TrustedCheck for FileManifestCheck {
    fn verify(&self, path: &Path) -> io::Result<bool> {
        if fs::metadata(path)?.len() > MAX_MANIFEST_FILE_BYTES {
            return Ok(false);
        }
        let bytes = fs::read(path)?;
        let Some(entries) = decode_xorb_manifest(&bytes, MAX_XET_CHUNKS_PER_FILE) else {
            return Ok(false);
        };
        Ok(compute_file_hash(&entries) == self.expected_file_hash)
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

struct DecodedXorbRange {
    fetch_chunk_start: usize,
    chunks: Vec<Vec<u8>>,
    entries: Vec<([u8; 32], u64)>,
    xorb_verified: bool,
}

#[derive(Clone, Hash, Eq, PartialEq)]
struct FetchRangeKey {
    xorb_hash: [u8; 32],
    fetch_url: String,
    fetch_chunk_start: usize,
    fetch_chunk_end: usize,
    url_range_start: u64,
    url_range_end: u64,
}

impl FetchRangeKey {
    fn from_term(term: &XetTermSpec) -> Self {
        Self {
            xorb_hash: term.xorb_hash,
            fetch_url: term.fetch_url.clone(),
            fetch_chunk_start: term.fetch_chunk_start,
            fetch_chunk_end: term.fetch_chunk_end,
            url_range_start: term.url_range_start,
            url_range_end: term.url_range_end,
        }
    }
}

/// Reconstructs a file from a validated [`XetReconstruction`] plan, reusing
/// verified chunks from `cache`, fetching and decoding binary xorb ranges on
/// cache misses, verifying keyed-BLAKE3 xorb/file hashes and whole-file SHA-256,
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
    publish_staging_create_only(&staging, destination)?;
    report.destination = destination.to_path_buf();
    Ok(report)
}

/// Parallel variant of [`reconstruct_xet_file_with`] that prefetches up to
/// [`MAX_CONCURRENT_XORB_FETCHES`] distinct xorb ranges concurrently within the
/// 128 MiB aggregate decoded memory cap (FP-166).
pub fn reconstruct_xet_file_parallel<F>(
    plan: &XetReconstruction,
    destination: &Path,
    cache: &mut ContentCache,
    provenance: Provenance,
    fetch_range: F,
) -> Result<XetTransferReport, XetError>
where
    F: Fn(&str, u64, u64) -> Result<Vec<u8>, String> + Send + Sync,
{
    if destination.exists() {
        return Err(XetError::DestinationExists(destination.to_path_buf()));
    }
    let staging = staging_path_for(destination)?;
    let mut report =
        reconstruct_xet_staging_parallel(plan, &staging, cache, provenance, fetch_range, |_| {
            Ok(())
        })?;
    publish_staging_create_only(&staging, destination)?;
    report.destination = destination.to_path_buf();
    Ok(report)
}

fn publish_staging_create_only(staging: &Path, destination: &Path) -> Result<(), XetError> {
    let _staging_guard = StagingGuard {
        path: staging,
        keep: false,
    };
    match fs::hard_link(staging, destination) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
            Err(XetError::DestinationExists(destination.to_path_buf()))
        }
        Err(err) => Err(XetError::Storage(err)),
    }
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
    cache.begin_deferred_index();
    let mut source = SequentialRangeSource { fetch_range };
    let result = reconstruct_terms(plan, staging, cache, provenance, &mut source, on_progress);
    let _ = cache.flush_index();
    result
}

/// Parallel variant of [`reconstruct_xet_staging_with`] that prefetches distinct
/// xorb ranges concurrently up to [`MAX_CONCURRENT_XORB_FETCHES`] while
/// preserving the 128 MiB decoded memory cap and zero-network warm cache path.
pub fn reconstruct_xet_staging_parallel<F>(
    plan: &XetReconstruction,
    staging: &Path,
    cache: &mut ContentCache,
    provenance: Provenance,
    fetch_range: F,
    on_progress: impl FnMut(u64) -> io::Result<()>,
) -> Result<XetTransferReport, XetError>
where
    F: Fn(&str, u64, u64) -> Result<Vec<u8>, String> + Send + Sync,
{
    cache.begin_deferred_index();
    let predicted = match predict_fetch_misses(plan, cache) {
        Ok(predicted) => predicted,
        Err(error) => {
            let _ = cache.flush_index();
            return Err(error);
        }
    };
    let abort = AtomicBool::new(false);
    let result = std::thread::scope(|scope| {
        let mut source = ParallelRangeSource::new(scope, plan, &predicted, &fetch_range, &abort);
        let outcome = reconstruct_terms(plan, staging, cache, provenance, &mut source, on_progress);
        if outcome.is_err() {
            source.abort();
        }
        source.drain();
        outcome
    });
    let _ = cache.flush_index();
    result
}

type ChunkEntry = ([u8; 32], u64);

fn xorb_manifest_usable(term: &XetTermSpec, manifest: Option<&[ChunkEntry]>) -> bool {
    manifest.is_some_and(|entries| {
        term.chunk_end <= entries.len()
            && entries[term.chunk_start..term.chunk_end]
                .iter()
                .map(|(_, len)| *len)
                .sum::<u64>()
                == term.unpacked_length
    })
}

/// The verified identity a chunk is expected to have, from the xorb manifest
/// when it covers the term, otherwise from the whole-file manifest.
fn expected_chunk_entry(
    manifest_usable: bool,
    manifest: Option<&[ChunkEntry]>,
    file_manifest: Option<&[ChunkEntry]>,
    chunk_idx: usize,
    file_chunk_cursor: usize,
) -> Option<ChunkEntry> {
    if manifest_usable {
        manifest.map(|entries| entries[chunk_idx])
    } else {
        file_manifest.and_then(|entries| entries.get(file_chunk_cursor).copied())
    }
}

/// Ranges the reconstruction will have to fetch: any range with a term chunk
/// that has no verified identity or no cache entry. Uses the same identity
/// logic as `reconstruct_terms` and the cache index only (no re-hashing).
fn predict_fetch_misses(
    plan: &XetReconstruction,
    cache: &mut ContentCache,
) -> Result<HashSet<FetchRangeKey>, XetError> {
    let expected_total_chunks: usize = plan.terms.iter().map(|t| t.chunk_end - t.chunk_start).sum();
    let file_manifest = load_verified_file_manifest(cache, plan.file_hash)?
        .filter(|entries| entries.len() == expected_total_chunks);
    let mut manifests: HashMap<[u8; 32], Option<Vec<ChunkEntry>>> = HashMap::new();
    let mut misses = HashSet::new();
    let mut cursor = 0usize;
    for term in &plan.terms {
        if let std::collections::hash_map::Entry::Vacant(slot) = manifests.entry(term.xorb_hash) {
            slot.insert(load_verified_manifest(cache, term.xorb_hash)?);
        }
        let manifest = manifests[&term.xorb_hash].as_deref();
        let usable = xorb_manifest_usable(term, manifest);
        let mut miss = false;
        for chunk_idx in term.chunk_start..term.chunk_end {
            let entry = expected_chunk_entry(
                usable,
                manifest,
                file_manifest.as_deref(),
                chunk_idx,
                cursor,
            );
            cursor += 1;
            miss |= entry.is_none_or(|(hash, _)| {
                cache
                    .lookup(&ContentId::from_xet_chunk_blake3_bytes(hash))
                    .is_none()
            });
        }
        if miss {
            misses.insert(FetchRangeKey::from_term(term));
        }
    }
    Ok(misses)
}

fn load_verified_manifest(
    cache: &mut ContentCache,
    xorb_hash: [u8; 32],
) -> Result<Option<Vec<ChunkEntry>>, XetError> {
    let manifest_id = ContentId::from_xet_xorb_manifest_bytes(xorb_hash);
    let check = XorbManifestCheck {
        expected_xorb_hash: xorb_hash,
    };
    match cache
        .acquire_verified(&manifest_id, &check)
        .map_err(XetError::Storage)?
    {
        Acquired::Hit(path) => {
            let bytes = fs::read(&path).map_err(XetError::Storage)?;
            cache.release(&manifest_id);
            Ok(decode_xorb_manifest(&bytes, MAX_XET_CHUNKS_PER_FILE))
        }
        Acquired::Miss | Acquired::FailedCheck => Ok(None),
    }
}

fn load_verified_file_manifest(
    cache: &mut ContentCache,
    file_hash: [u8; 32],
) -> Result<Option<Vec<ChunkEntry>>, XetError> {
    let manifest_id = ContentId::from_xet_file_manifest_bytes(file_hash);
    let check = FileManifestCheck {
        expected_file_hash: file_hash,
    };
    match cache
        .acquire_verified(&manifest_id, &check)
        .map_err(XetError::Storage)?
    {
        Acquired::Hit(path) => {
            let bytes = fs::read(&path).map_err(XetError::Storage)?;
            cache.release(&manifest_id);
            Ok(decode_xorb_manifest(&bytes, MAX_XET_CHUNKS_PER_FILE))
        }
        Acquired::Miss | Acquired::FailedCheck => Ok(None),
    }
}

fn fetch_and_decode_range<F>(
    term: &XetTermSpec,
    fetch_range: &mut F,
    range_requests: &mut usize,
    max_unpacked: usize,
) -> Result<DecodedXorbRange, XetError>
where
    F: FnMut(&str, u64, u64) -> Result<Vec<u8>, String>,
{
    let range_span = term
        .url_range_end
        .checked_sub(term.url_range_start)
        .and_then(|d| d.checked_add(1))
        .filter(|&span| span <= MAX_XORB_FETCH_BYTES)
        .ok_or_else(|| {
            XetError::MalformedMetadata("xorb url_range invalid or exceeds fetch limit".into())
        })?;
    let expected_span = usize::try_from(range_span)
        .map_err(|_| XetError::MalformedMetadata("xorb url_range span overflow".into()))?;
    let payload = fetch_range(&term.fetch_url, term.url_range_start, term.url_range_end)
        .map_err(XetError::Transport)?;
    *range_requests += 1;
    if payload.len() != expected_span {
        return Err(XetError::Transport(format!(
            "xorb range {}..={} returned {} bytes, expected {expected_span}",
            term.url_range_start,
            term.url_range_end,
            payload.len()
        )));
    }

    let expected_chunks = term
        .fetch_chunk_end
        .checked_sub(term.fetch_chunk_start)
        .filter(|&n| n > 0 && n <= MAX_XET_CHUNKS_PER_FILE)
        .ok_or_else(|| XetError::MalformedMetadata("invalid fetch chunk range".into()))?;
    let chunks = decode_xorb_chunks(
        &payload,
        expected_chunks,
        MAX_XET_CHUNK_BYTES as usize,
        max_unpacked.min(MAX_XORB_UNPACKED_BYTES),
    )
    .map_err(XetError::MalformedXorb)?;

    let entries: Vec<([u8; 32], u64)> = chunks
        .iter()
        .map(|chunk| (compute_chunk_hash(chunk), chunk.len() as u64))
        .collect();

    // If the fetched range begins at chunk 0 and its Merkle root matches
    // `term.xorb_hash`, the xorb is cryptographically verified immediately.
    // Otherwise (partial xorb slice or prefix of a multi-file xorb), caching is
    // deferred until the whole-file keyed-BLAKE3 `file_hash` and listing SHA-256
    // pass before publication.
    let xorb_verified =
        term.fetch_chunk_start == 0 && compute_xorb_hash(&entries) == term.xorb_hash;

    Ok(DecodedXorbRange {
        fetch_chunk_start: term.fetch_chunk_start,
        chunks,
        entries,
        xorb_verified,
    })
}

fn write_chunk_bytes(
    bytes: &[u8],
    skip_remaining: &mut u64,
    staging: &mut File,
    file_hasher: &mut Sha256,
    written_bytes: &mut u64,
) -> Result<u64, XetError> {
    let len = bytes.len() as u64;
    if *skip_remaining >= len {
        *skip_remaining -= len;
        return Ok(0);
    }
    let slice = &bytes[*skip_remaining as usize..];
    *skip_remaining = 0;
    staging.write_all(slice).map_err(XetError::Storage)?;
    file_hasher.update(slice);
    let wrote = slice.len() as u64;
    *written_bytes += wrote;
    Ok(wrote)
}

trait RangeSource {
    fn prefetch(&mut self, held_decoded_bytes: usize);
    fn fetch(
        &mut self,
        key: &FetchRangeKey,
        term: &XetTermSpec,
        held_decoded_bytes: usize,
        range_requests: &mut usize,
    ) -> Result<DecodedXorbRange, XetError>;
    /// True when this range is already being fetched (or has been): the main
    /// loop then consumes it instead of re-reading the cache.
    fn has_prefetched(&self, _key: &FetchRangeKey) -> bool {
        false
    }
    fn abort(&mut self) {}
}

struct SequentialRangeSource<F> {
    fetch_range: F,
}

impl<F> RangeSource for SequentialRangeSource<F>
where
    F: FnMut(&str, u64, u64) -> Result<Vec<u8>, String>,
{
    fn prefetch(&mut self, _held_decoded_bytes: usize) {}

    fn fetch(
        &mut self,
        _key: &FetchRangeKey,
        term: &XetTermSpec,
        _held_decoded_bytes: usize,
        range_requests: &mut usize,
    ) -> Result<DecodedXorbRange, XetError> {
        fetch_and_decode_range(
            term,
            &mut self.fetch_range,
            range_requests,
            MAX_XORB_UNPACKED_BYTES,
        )
    }
}

/// Peak working-set budget for parallel admission: the sequential worst case
/// (one 128 MiB compressed range being decoded into 128 MiB, plus the 64 MiB
/// deferred cache). Ranges beyond the first in flight are admitted only while
/// held + deferred + in-flight estimates stay within it.
const PARALLEL_MEMORY_BUDGET: usize =
    MAX_XORB_FETCH_BYTES as usize + MAX_XORB_UNPACKED_BYTES + MAX_DEFERRED_CACHE_BYTES;

type RangeHandle<'scope> =
    std::thread::ScopedJoinHandle<'scope, Result<DecodedXorbRange, XetError>>;

struct PlannedRange {
    key: FetchRangeKey,
    term: XetTermSpec,
    /// Enforced decode limit: this file's term bytes for the range plus
    /// `MAX_XET_CHUNK_BYTES` for every fetched chunk no term uses.
    max_unpacked: usize,
    /// `max_unpacked` plus the compressed span held while decoding.
    est_bytes: usize,
}

struct ParallelRangeSource<'scope, 'env, F> {
    scope: &'scope std::thread::Scope<'scope, 'env>,
    fetch_range: &'env F,
    abort: &'env AtomicBool,
    /// Predicted cache misses in first-use order.
    pending: VecDeque<PlannedRange>,
    /// Every distinct range of the plan, for misses the prediction missed.
    planned: HashMap<FetchRangeKey, (usize, usize)>,
    /// Live worker threads, oldest first; never more than the fetch limit.
    in_flight: Vec<(FetchRangeKey, RangeHandle<'scope>, usize)>,
    /// Joined early to free a thread slot, not yet consumed.
    ready: Vec<(FetchRangeKey, Result<DecodedXorbRange, XetError>, usize)>,
    outstanding_bytes: usize,
}

impl<'scope, 'env, F> ParallelRangeSource<'scope, 'env, F>
where
    F: Fn(&str, u64, u64) -> Result<Vec<u8>, String> + Send + Sync,
{
    fn new(
        scope: &'scope std::thread::Scope<'scope, 'env>,
        plan: &XetReconstruction,
        predicted_misses: &HashSet<FetchRangeKey>,
        fetch_range: &'env F,
        abort: &'env AtomicBool,
    ) -> Self {
        let mut order: Vec<(FetchRangeKey, XetTermSpec)> = Vec::new();
        // Covered chunk indices are bounded by the plan's own term chunks, so
        // hostile fetch spans cannot inflate this bookkeeping.
        let mut known: HashMap<FetchRangeKey, (u64, HashSet<usize>)> = HashMap::new();
        for term in &plan.terms {
            let key = FetchRangeKey::from_term(term);
            let entry = known.entry(key.clone()).or_insert_with(|| {
                order.push((key.clone(), term.clone()));
                (0, HashSet::new())
            });
            entry.0 = entry.0.saturating_add(term.unpacked_length);
            entry.1.extend(
                (term.chunk_start.max(term.fetch_chunk_start)
                    ..term.chunk_end.min(term.fetch_chunk_end))
                    .take(MAX_XET_CHUNKS_PER_FILE),
            );
        }
        let mut pending = VecDeque::new();
        let mut planned = HashMap::new();
        for (key, term) in order {
            let (term_bytes, covered) = &known[&key];
            let span = key.fetch_chunk_end.saturating_sub(key.fetch_chunk_start);
            let uncovered = span.saturating_sub(covered.len()) as u64;
            let max_unpacked = usize::try_from(
                term_bytes.saturating_add(uncovered.saturating_mul(MAX_XET_CHUNK_BYTES)),
            )
            .unwrap_or(usize::MAX)
            .min(MAX_XORB_UNPACKED_BYTES);
            let compressed = usize::try_from(
                key.url_range_end
                    .saturating_sub(key.url_range_start)
                    .saturating_add(1)
                    .min(MAX_XORB_FETCH_BYTES),
            )
            .unwrap_or(MAX_XORB_FETCH_BYTES as usize);
            let est_bytes = max_unpacked.saturating_add(compressed);
            planned.insert(key.clone(), (max_unpacked, est_bytes));
            if predicted_misses.contains(&key) {
                pending.push_back(PlannedRange {
                    key,
                    term,
                    max_unpacked,
                    est_bytes,
                });
            }
        }
        Self {
            scope,
            fetch_range,
            abort,
            pending,
            planned,
            in_flight: Vec::new(),
            ready: Vec::new(),
            outstanding_bytes: 0,
        }
    }

    fn spawn_range(&mut self, range: PlannedRange) {
        let fetch_range = self.fetch_range;
        let abort = self.abort;
        let PlannedRange {
            key,
            term,
            max_unpacked,
            est_bytes,
        } = range;
        let handle = self.scope.spawn(move || {
            let mut local_reqs = 0;
            let mut f = |url: &str, start: u64, end: u64| {
                if abort.load(Ordering::Acquire) {
                    return Err("xet reconstruction aborted".to_string());
                }
                fetch_range(url, start, end)
            };
            fetch_and_decode_range(&term, &mut f, &mut local_reqs, max_unpacked)
        });
        self.outstanding_bytes = self.outstanding_bytes.saturating_add(est_bytes);
        self.in_flight.push((key, handle, est_bytes));
    }

    /// Joins the oldest worker into `ready` so a thread slot frees up.
    fn park_oldest(&mut self) {
        if self.in_flight.is_empty() {
            return;
        }
        let (key, handle, est) = self.in_flight.remove(0);
        let result = join_range(handle);
        self.ready.push((key, result, est));
    }

    fn take_result(
        &mut self,
        key: &FetchRangeKey,
    ) -> Option<(Result<DecodedXorbRange, XetError>, usize)> {
        if let Some(pos) = self.ready.iter().position(|(k, _, _)| k == key) {
            let (_, result, est) = self.ready.remove(pos);
            return Some((result, est));
        }
        let pos = self.in_flight.iter().position(|(k, _, _)| k == key)?;
        let (_, handle, est) = self.in_flight.remove(pos);
        Some((join_range(handle), est))
    }

    /// Joins every remaining worker so none outlives the reconstruction and a
    /// worker panic surfaces as an error, not a re-panic at scope exit.
    fn drain(&mut self) {
        for (_, handle, _) in self.in_flight.drain(..) {
            let _ = join_range(handle);
        }
        self.ready.clear();
        self.pending.clear();
        self.outstanding_bytes = 0;
    }
}

fn join_range(handle: RangeHandle<'_>) -> Result<DecodedXorbRange, XetError> {
    handle
        .join()
        .unwrap_or_else(|_| Err(XetError::Transport("xet fetch worker panicked".into())))
}

impl<'scope, 'env, F> RangeSource for ParallelRangeSource<'scope, 'env, F>
where
    F: Fn(&str, u64, u64) -> Result<Vec<u8>, String> + Send + Sync,
{
    fn prefetch(&mut self, held_bytes: usize) {
        if self.abort.load(Ordering::Acquire) {
            return;
        }
        while self.in_flight.len() < MAX_CONCURRENT_XORB_FETCHES {
            let Some(next) = self.pending.front() else {
                break;
            };
            let nothing_outstanding = self.in_flight.is_empty() && self.ready.is_empty();
            if !nothing_outstanding
                && held_bytes
                    .saturating_add(self.outstanding_bytes)
                    .saturating_add(next.est_bytes)
                    > PARALLEL_MEMORY_BUDGET
            {
                break;
            }
            let next = self.pending.pop_front().expect("front checked");
            self.spawn_range(next);
        }
    }

    fn has_prefetched(&self, key: &FetchRangeKey) -> bool {
        self.in_flight.iter().any(|(k, _, _)| k == key)
            || self.ready.iter().any(|(k, _, _)| k == key)
    }

    fn fetch(
        &mut self,
        key: &FetchRangeKey,
        term: &XetTermSpec,
        held_bytes: usize,
        range_requests: &mut usize,
    ) -> Result<DecodedXorbRange, XetError> {
        if !self.has_prefetched(key) {
            // Not started yet (memory-deferred, or a predicted cache hit that
            // failed its check): run it on a worker so the main thread never
            // adds a fetch beyond the thread limit.
            let range = match self.pending.iter().position(|r| &r.key == key) {
                Some(pos) => self.pending.remove(pos).expect("position checked"),
                None => {
                    let (max_unpacked, est_bytes) = self
                        .planned
                        .get(key)
                        .copied()
                        .unwrap_or((MAX_XORB_UNPACKED_BYTES, PARALLEL_MEMORY_BUDGET));
                    PlannedRange {
                        key: key.clone(),
                        term: term.clone(),
                        max_unpacked,
                        est_bytes,
                    }
                }
            };
            while self.in_flight.len() >= MAX_CONCURRENT_XORB_FETCHES {
                self.park_oldest();
            }
            self.spawn_range(range);
        }
        let (result, est) = self.take_result(key).expect("range is in flight or ready");
        self.outstanding_bytes = self.outstanding_bytes.saturating_sub(est);
        let decoded = result?;
        *range_requests += 1;
        self.prefetch(held_bytes.saturating_add(decoded_range_bytes(&decoded)));
        Ok(decoded)
    }

    fn abort(&mut self) {
        self.abort.store(true, Ordering::Release);
        self.pending.clear();
    }
}

fn decoded_range_bytes(decoded: &DecodedXorbRange) -> usize {
    decoded.chunks.iter().map(Vec::len).sum()
}

fn reconstruct_terms<S: RangeSource>(
    plan: &XetReconstruction,
    staging_path: &Path,
    cache: &mut ContentCache,
    provenance: Provenance,
    range_source: &mut S,
    mut on_progress: impl FnMut(u64) -> io::Result<()>,
) -> Result<XetTransferReport, XetError> {
    let started = Instant::now();
    if plan.offset_into_first_range != 0 {
        return Err(XetError::MalformedMetadata(
            "non-zero offset_into_first_range is unsupported for whole-file reconstruction".into(),
        ));
    }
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
    let mut skip_remaining = plan.offset_into_first_range;
    let mut total_chunks: usize = 0;
    let mut reused_chunks: usize = 0;
    let mut reused_bytes: u64 = 0;
    let mut fetched_chunks: usize = 0;
    let mut fetched_bytes: u64 = 0;
    let mut range_requests: usize = 0;
    let mut file_chunk_entries: Vec<([u8; 32], u64)> = Vec::new();
    let mut deferred_cache_chunks: Vec<([u8; 32], Vec<u8>)> = Vec::new();
    let mut deferred_cache_bytes: usize = 0;
    let mut fetched_ranges: HashMap<FetchRangeKey, DecodedXorbRange> = HashMap::new();
    let mut held_decoded_bytes: usize = 0;
    let mut last_term_for_key: HashMap<FetchRangeKey, usize> = HashMap::new();
    for (idx, term) in plan.terms.iter().enumerate() {
        last_term_for_key.insert(FetchRangeKey::from_term(term), idx);
    }
    let mut copy_buf = vec![0u8; 64 * 1024];
    let expected_total_chunks: usize = plan.terms.iter().map(|t| t.chunk_end - t.chunk_start).sum();
    let file_manifest = load_verified_file_manifest(cache, plan.file_hash)?
        .filter(|entries| entries.len() == expected_total_chunks);
    let mut file_chunk_cursor: usize = 0;
    range_source.prefetch(0);

    for (term_index, term) in plan.terms.iter().enumerate() {
        let term_chunk_count = term.chunk_end - term.chunk_start;
        total_chunks += term_chunk_count;

        let manifest = load_verified_manifest(cache, term.xorb_hash)?;
        let manifest_usable = xorb_manifest_usable(term, manifest.as_deref());

        let mut term_unpacked_seen: u64 = 0;
        let range_key = FetchRangeKey::from_term(term);

        for chunk_idx in term.chunk_start..term.chunk_end {
            let expected_entry = expected_chunk_entry(
                manifest_usable,
                manifest.as_deref(),
                file_manifest.as_deref(),
                chunk_idx,
                file_chunk_cursor,
            );
            file_chunk_cursor += 1;

            // Try verified local cache reuse when a verified xorb or file manifest
            // supplies the expected keyed-BLAKE3 chunk identity. A range already
            // being prefetched is consumed instead, so no worker result is left
            // unclaimed.
            if let Some((chunk_hash, chunk_len)) = expected_entry
                && !fetched_ranges.contains_key(&range_key)
                && !range_source.has_prefetched(&range_key)
            {
                let chunk_id = ContentId::from_xet_chunk_blake3_bytes(chunk_hash);
                let check = ChunkBlake3Check {
                    expected: chunk_hash,
                    expected_len: chunk_len,
                };
                if let Acquired::Hit(cached_path) = cache
                    .acquire_verified(&chunk_id, &check)
                    .map_err(XetError::Storage)?
                {
                    let mut src = File::open(&cached_path).map_err(XetError::Storage)?;
                    let mut copied: u64 = 0;
                    loop {
                        let n = src.read(&mut copy_buf).map_err(XetError::Storage)?;
                        if n == 0 {
                            break;
                        }
                        write_chunk_bytes(
                            &copy_buf[..n],
                            &mut skip_remaining,
                            &mut staging,
                            &mut file_hasher,
                            &mut written_bytes,
                        )?;
                        copied += n as u64;
                    }
                    cache.release(&chunk_id);
                    if copied != chunk_len {
                        return Err(XetError::Storage(io::Error::new(
                            io::ErrorKind::UnexpectedEof,
                            "cached Xet chunk changed size during read",
                        )));
                    }
                    term_unpacked_seen += chunk_len;
                    file_chunk_entries.push((chunk_hash, chunk_len));
                    reused_chunks += 1;
                    reused_bytes += chunk_len;
                    on_progress(written_bytes).map_err(XetError::Storage)?;
                    continue;
                }
            }

            // Cache miss or no verified manifest: fetch & decode the xorb range once.
            if !fetched_ranges.contains_key(&range_key) {
                let decoded = range_source.fetch(
                    &range_key,
                    term,
                    held_decoded_bytes.saturating_add(deferred_cache_bytes),
                    &mut range_requests,
                )?;
                let rel_start = term
                    .chunk_start
                    .checked_sub(decoded.fetch_chunk_start)
                    .ok_or_else(|| {
                        XetError::MalformedXorb(
                            "term chunk_start precedes fetched xorb range".into(),
                        )
                    })?;
                let rel_end = term
                    .chunk_end
                    .checked_sub(decoded.fetch_chunk_start)
                    .filter(|&end| end <= decoded.entries.len() && rel_start <= end)
                    .ok_or_else(|| {
                        XetError::MalformedXorb("term chunk_end exceeds fetched xorb range".into())
                    })?;
                let decoded_term_sum: u64 = decoded.entries[rel_start..rel_end]
                    .iter()
                    .map(|(_, len)| *len)
                    .sum();
                if decoded_term_sum != term.unpacked_length {
                    return Err(XetError::MalformedXorb(format!(
                        "term {term_index} decoded {decoded_term_sum} bytes, expected unpacked_length {}",
                        term.unpacked_length
                    )));
                }
                if decoded.xorb_verified
                    && let Some(manifest_bytes) = encode_xorb_manifest(&decoded.entries)
                {
                    let manifest_id = ContentId::from_xet_xorb_manifest_bytes(term.xorb_hash);
                    let _ = cache.insert_bytes(
                        &manifest_id,
                        &manifest_bytes,
                        CachedVerification::PieceHashes,
                        provenance,
                    );
                }
                held_decoded_bytes =
                    held_decoded_bytes.saturating_add(decoded_range_bytes(&decoded));
                fetched_ranges.insert(range_key.clone(), decoded);
            }

            let decoded = fetched_ranges
                .get(&range_key)
                .expect("decoded xorb range inserted above");
            let rel_idx = chunk_idx
                .checked_sub(decoded.fetch_chunk_start)
                .filter(|&idx| idx < decoded.chunks.len())
                .ok_or_else(|| {
                    XetError::MalformedXorb("chunk index outside decoded xorb range".into())
                })?;
            let chunk_bytes = &decoded.chunks[rel_idx];
            let (chunk_hash, chunk_len) = decoded.entries[rel_idx];

            write_chunk_bytes(
                chunk_bytes,
                &mut skip_remaining,
                &mut staging,
                &mut file_hasher,
                &mut written_bytes,
            )?;
            term_unpacked_seen += chunk_len;
            file_chunk_entries.push((chunk_hash, chunk_len));

            if decoded.xorb_verified {
                let chunk_id = ContentId::from_xet_chunk_blake3_bytes(chunk_hash);
                let _ = cache.insert_bytes(
                    &chunk_id,
                    chunk_bytes,
                    CachedVerification::PieceHashes,
                    provenance,
                );
            } else if deferred_cache_bytes.saturating_add(chunk_bytes.len())
                <= MAX_DEFERRED_CACHE_BYTES
            {
                deferred_cache_bytes += chunk_bytes.len();
                deferred_cache_chunks.push((chunk_hash, chunk_bytes.clone()));
            }

            fetched_chunks += 1;
            fetched_bytes += chunk_len;
            on_progress(written_bytes).map_err(XetError::Storage)?;
        }

        // Release decoded xorb memory as soon as no later term references it.
        if last_term_for_key.get(&range_key) == Some(&term_index)
            && let Some(removed) = fetched_ranges.remove(&range_key)
        {
            held_decoded_bytes = held_decoded_bytes.saturating_sub(decoded_range_bytes(&removed));
            range_source.prefetch(held_decoded_bytes.saturating_add(deferred_cache_bytes));
        }

        if term_unpacked_seen != term.unpacked_length {
            return Err(XetError::MalformedXorb(format!(
                "term {term_index} produced {term_unpacked_seen} bytes, expected {}",
                term.unpacked_length
            )));
        }
    }

    if written_bytes != plan.total_bytes {
        return Err(XetError::Transport(format!(
            "reconstructed {written_bytes} bytes, expected {}",
            plan.total_bytes
        )));
    }

    // Unconditionally verify whole-file Xet keyed-BLAKE3 Merkle file hash
    // before publication.
    let observed_file_hash = compute_file_hash(&file_chunk_entries);
    if observed_file_hash != plan.file_hash {
        return Err(XetError::FileHashMismatch {
            expected: xet_hash_to_hex(&plan.file_hash),
            observed: xet_hash_to_hex(&observed_file_hash),
        });
    }

    // Verify Hub-listing SHA-256 before publication.
    let observed_bytes: [u8; 32] = file_hasher.finalize().into();
    let observed_sha256 = standard_hex(&observed_bytes);
    if let Some(expected) = plan.expected_file_sha256.as_deref()
        && observed_sha256 != expected
    {
        return Err(XetError::FileDigestMismatch {
            expected: expected.to_owned(),
            observed: observed_sha256,
        });
    }

    // Only cache partial-xorb chunks and the whole-file manifest after all
    // file-level integrity checks pass.
    for (chunk_hash, chunk_bytes) in deferred_cache_chunks {
        let chunk_id = ContentId::from_xet_chunk_blake3_bytes(chunk_hash);
        let _ = cache.insert_bytes(
            &chunk_id,
            &chunk_bytes,
            CachedVerification::PieceHashes,
            provenance,
        );
    }
    if let Some(manifest_bytes) = encode_xorb_manifest(&file_chunk_entries) {
        let manifest_id = ContentId::from_xet_file_manifest_bytes(plan.file_hash);
        let _ = cache.insert_bytes(
            &manifest_id,
            &manifest_bytes,
            CachedVerification::PieceHashes,
            provenance,
        );
    }

    staging.sync_all().map_err(XetError::Storage)?;
    staging_guard.preserve();

    Ok(XetTransferReport {
        destination: staging_path.to_path_buf(),
        total_bytes: written_bytes,
        observed_sha256,
        total_chunks,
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
    reconstruct_xet_file_parallel(
        plan,
        destination,
        cache,
        provenance,
        |url, range_start, range_end| {
            let range_len = range_end
                .checked_sub(range_start)
                .and_then(|d| d.checked_add(1))
                .filter(|&len| len <= MAX_XORB_FETCH_BYTES)
                .ok_or_else(|| "xorb range invalid or exceeds fetch limit".to_owned())?;
            let expected_len =
                usize::try_from(range_len).map_err(|_| "xorb range length overflow".to_owned())?;
            let context = fetchpath_http::RequestContext::default();
            let mut status: u32 = 0;
            let mut body = Vec::with_capacity(expected_len);
            fetchpath_http::fetch_single_request(
                url,
                &context,
                64 * 1024,
                Some((range_start, range_len)),
                Duration::from_secs(60),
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
