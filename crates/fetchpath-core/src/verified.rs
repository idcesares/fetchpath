//! Multi-source verified downloads with selective, trusted-piece repair.
//!
//! What this path may and may not claim:
//!
//! * A digest computed here is an **observed local digest** compared against a
//!   digest supplied by whoever wrote the metadata. It is never publisher
//!   authenticity evidence, and no type or field in this module says otherwise.
//! * Trusted piece hashes localize damage to exact byte ranges, so only the
//!   failing ranges are re-fetched and a repair count is real.
//! * With only a whole-file digest there is **no fault localization**. A
//!   mismatch discards the whole staged file and restarts conservatively from
//!   another mirror, and [`VerifiedDownload::repaired_pieces`] stays empty.
//! * Nothing reaches the destination unless the required verification passed.
//!   Publication still goes through the existing create-only fence and the
//!   cancellation race gate.

use std::collections::VecDeque;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use fetchpath_cache::{
    Acquired, CachedVerification, ContentCache, ContentId, Provenance, TrustedCheck,
};
use fetchpath_http::{
    BandwidthPacer, ConnectionPartition, RequestContext as HttpRequestContext, SingleTransferError,
    TransferError, fetch_single_request,
};
use fetchpath_metalink::{MetalinkFile, PieceMap};
use fetchpath_storage::{
    CheckpointPhase, CheckpointRecord, CheckpointStore, FaultInjector, NoFaults, sha256_file,
};
use sha2::{Digest, Sha256};

use crate::checkpoint::{ResponseHeaders, source_key_with_context};
use crate::transfer;
use crate::{
    BUFFER_BYTES, CancelCleanup, CancellationToken, DownloadError, DownloadRequest, RequestContext,
};

/// Mirror list length this path will consider. Everything past it is ignored so
/// no loop is unbounded in the number of sources.
pub const MAX_MIRRORS: usize = 32;
/// Whole-file attempts across all mirrors.
pub const MAX_WHOLE_FILE_ATTEMPTS: u32 = 6;
/// Verify/repair passes over one staged file.
pub const MAX_REPAIR_ROUNDS: u32 = 3;
/// Mirrors tried for one damaged piece.
pub const MAX_REPAIR_MIRRORS_PER_PIECE: u32 = 3;
/// Maximum mirrors striped concurrently on the unified extent planner (FP-153).
/// Each active worker still reserves from the process-wide HTTP budget.
pub const MAX_CONCURRENT_MIRROR_ATTEMPTS: usize = 4;
/// Minimum declared file size before concurrent multi-mirror striping engages
/// by default; smaller files finish in one request without range overhead.
pub const DEFAULT_MIN_STRIPE_BYTES: u64 = 64 * 1024;
/// Default wall-clock ceiling for one mirror request. A mirror that exceeds it
/// is abandoned and de-prioritised rather than allowed to stall the transfer.
pub const DEFAULT_MIRROR_ATTEMPT_TIMEOUT: Duration = Duration::from_secs(120);
/// Lowest advisory priority, matching RFC 5854.
pub const LOWEST_PRIORITY: u32 = 999_999;

const READ_BUFFER_BYTES: usize = 64 * 1024;

/// One mirror for the same representation. `priority` is advisory; lower is
/// preferred, and measured behavior overrides it.
#[derive(Clone, Eq, PartialEq)]
pub struct MirrorSource {
    pub url: String,
    pub priority: u32,
    pub location: Option<String>,
}

impl std::fmt::Debug for MirrorSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MirrorSource")
            .field("url", &redact_mirror_url(&self.url))
            .field("priority", &self.priority)
            .field("location", &self.location)
            .finish()
    }
}

fn redact_mirror_url(raw: &str) -> String {
    let Some(scheme_end) = raw.find("://") else {
        return "[REDACTED_URL]".to_owned();
    };
    let (without_frag, had_frag) = match raw.split_once('#') {
        Some((before, _)) => (before, true),
        None => (raw, false),
    };
    let (without_query, had_query) = match without_frag.split_once('?') {
        Some((before, _)) => (before, true),
        None => (without_frag, false),
    };
    let scheme_prefix = &without_query[..scheme_end + 3];
    let after_scheme = &without_query[scheme_end + 3..];
    let authority_end = after_scheme.find('/').unwrap_or(after_scheme.len());
    let authority = &after_scheme[..authority_end];
    let path = &after_scheme[authority_end..];
    let redacted_authority = match authority.rsplit_once('@') {
        Some((_, host_port)) => format!("[REDACTED]@{host_port}"),
        None => authority.to_owned(),
    };
    let mut rendered = format!("{scheme_prefix}{redacted_authority}{path}");
    if had_query {
        rendered.push_str("?[REDACTED]");
    }
    if had_frag {
        rendered.push_str("#[REDACTED]");
    }
    rendered
}

impl MirrorSource {
    pub fn new(url: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            priority: LOWEST_PRIORITY,
            location: None,
        }
    }

    pub fn with_priority(url: impl Into<String>, priority: u32) -> Self {
        Self {
            priority,
            ..Self::new(url)
        }
    }
}

/// How strongly the published bytes were checked. Callers must be able to tell
/// these apart, because they are not the same promise.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum VerificationLevel {
    /// Every piece matched a trusted piece hash, the staged size matched the
    /// piece map, and a whole-file digest, if supplied, also matched.
    PieceHashes,
    /// Only a whole-file digest was available and it matched. Nothing about
    /// which bytes were wrong could have been known if it had not.
    FinalHashOnly,
    /// No trusted digest was supplied. The bytes are unverified.
    Unverified,
}

/// Where the published bytes actually came from.
///
/// This is not a performance label. Completion from a local source is reuse,
/// not throughput, so a benchmark must exclude or flag any completion whose
/// source is not [`DeliverySource::Network`], and an interface must say the
/// file came from cache rather than report an implausible transfer rate.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DeliverySource {
    Network,
    LocalCache,
    /// A paired device, identified by the SHA-256 of its identity key. The
    /// bytes were re-verified here against this request's own trusted digest.
    Peer {
        fingerprint: [u8; 32],
    },
}

/// A device that may hold content by trusted identity.
///
/// A peer is a source, never an authority: whatever it writes is untrusted
/// until this crate has checked it against the request's own digests. The
/// transport lives outside this crate.
pub trait PeerSource {
    /// SHA-256 of the peer's identity key. An identifier for reports, never a
    /// credential.
    fn fingerprint(&self) -> [u8; 32];

    /// Writes the peer's copy of `id` into `into`, reading at most `ceiling`
    /// bytes. `Ok(false)` means the peer does not have it, would not share it,
    /// or could not be reached.
    fn fetch(&self, id: &ContentId, ceiling: u64, into: &Path) -> io::Result<bool>;
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PeerOutcome {
    /// Never asked: an earlier source completed the download first.
    Unused,
    /// Delivered the bytes that were published.
    Delivered,
    /// Did not have it, refused, or could not be reached.
    Unavailable,
    /// Delivered bytes that failed the trusted check. They were discarded
    /// unpublished and the peer was not asked again for this download.
    Corrupt,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PeerReport {
    pub fingerprint: [u8; 32],
    pub outcome: PeerOutcome,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MirrorOutcome {
    /// Never attempted.
    Unused,
    /// Delivered the bytes that were finally published.
    Delivered,
    /// Contributed at least one verified repaired piece.
    Repaired,
    /// Delivered bytes that failed a trusted digest.
    Corrupt,
    /// Exceeded the per-attempt time ceiling.
    Slow,
    /// Refused the connection, was unreachable, or never began a response.
    Offline,
    /// Answered, but not with a usable representation.
    ProtocolFailure,
    /// Not an `http://` or `https://` mirror, so this path never used it.
    Unsupported,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MirrorReport {
    pub mirror_index: usize,
    /// The mirror URL with any query string removed, so a signed URL never
    /// reaches a report, a log, or evidence.
    pub redacted_url: String,
    pub priority: u32,
    pub attempts: u32,
    pub bytes_delivered: u64,
    pub corrupt_observations: u32,
    pub slow_observations: u32,
    pub offline_observations: u32,
    pub protocol_failures: u32,
    /// True once measured behavior pushed this mirror behind its advisory
    /// priority, or removed it from consideration entirely.
    pub deprioritised: bool,
    pub outcome: MirrorOutcome,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct VerifiedDownload {
    pub destination: PathBuf,
    pub bytes: u64,
    /// An observed local digest, not publisher-authenticity evidence.
    pub observed_sha256: String,
    pub verification: VerificationLevel,
    /// Where the bytes came from. Reuse is not throughput.
    pub source: DeliverySource,
    /// Piece indices that trusted piece hashes localized, re-fetched, and
    /// re-verified. Only ever non-empty for [`VerificationLevel::PieceHashes`].
    pub repaired_pieces: Vec<usize>,
    /// Whole-file restarts forced by a digest that localized nothing.
    pub conservative_restarts: u32,
    pub mirrors: Vec<MirrorReport>,
    /// One report per peer offered, in the order offered. Empty when no peer
    /// was offered.
    pub peers: Vec<PeerReport>,
    pub staging_cleanup_pending: Option<PathBuf>,
}

#[derive(Debug)]
pub enum VerifiedDownloadError {
    /// No `http://` or `https://` mirror was supplied.
    NoUsableMirror,
    InvalidDestination(PathBuf),
    DestinationExists {
        destination: PathBuf,
        staging: Option<PathBuf>,
    },
    Cancelled {
        staging: Option<PathBuf>,
    },
    /// Every mirror failed to deliver a usable representation.
    MirrorsExhausted {
        detail: String,
        mirrors: Vec<MirrorReport>,
        staging: Option<PathBuf>,
    },
    /// Bytes arrived but the required verification never passed, so nothing was
    /// published.
    VerificationFailed {
        detail: String,
        mirrors: Vec<MirrorReport>,
        staging: Option<PathBuf>,
    },
    Storage {
        path: PathBuf,
        detail: String,
        staging: Option<PathBuf>,
    },
}

impl std::fmt::Display for VerifiedDownloadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoUsableMirror => write!(
                f,
                "input.no_usable_mirror: no http:// or https:// mirror was supplied"
            ),
            Self::InvalidDestination(path) => write!(
                f,
                "input.invalid_destination: {} needs a file name",
                path.display()
            ),
            Self::DestinationExists { destination, .. } => write!(
                f,
                "storage.destination_conflict: {} already exists",
                destination.display()
            ),
            Self::Cancelled {
                staging: Some(path),
            } => {
                write!(f, "cancelled; retained staging file {}", path.display())
            }
            Self::Cancelled { staging: None } => write!(f, "cancelled; staging file removed"),
            Self::MirrorsExhausted { detail, .. } => {
                write!(f, "source.mirrors_exhausted: {detail}")
            }
            Self::VerificationFailed { detail, .. } => {
                write!(f, "verification.failed: {detail}; nothing was published")
            }
            Self::Storage { path, detail, .. } => {
                write!(
                    f,
                    "{} at {}: {detail}",
                    crate::storage_code(detail),
                    path.display()
                )
            }
        }
    }
}

impl std::error::Error for VerifiedDownloadError {}

#[derive(Clone)]
pub struct VerifiedDownloadRequest {
    pub mirrors: Vec<MirrorSource>,
    pub destination: PathBuf,
    pub cancellation: CancellationToken,
    pub cancel_cleanup: CancelCleanup,
    pub context: RequestContext,
    /// The size the metadata declares, when there is no piece map to declare it.
    pub expected_bytes: Option<u64>,
    /// A whole-file SHA-256 supplied by the metadata author, lowercase hex.
    pub expected_sha256: Option<String>,
    /// Trusted piece hashes. Their presence is what makes selective repair, and
    /// therefore any repair claim, possible.
    pub pieces: Option<PieceMap>,
    pub mirror_attempt_timeout: Duration,
    /// Maximum mirrors to stripe concurrently (clamped to
    /// `1..=MAX_CONCURRENT_MIRROR_ATTEMPTS`).
    pub max_concurrent_mirrors: usize,
    /// Minimum declared file size before concurrent multi-mirror striping runs.
    pub min_stripe_bytes: u64,
    /// Optional hierarchical bandwidth pacer (global + per-job ceilings).
    pub pacer: Option<Arc<BandwidthPacer>>,
    /// Optional isolated `(principal, credential_scope)` connection pool.
    pub pool: Option<Arc<ConnectionPartition>>,
}

impl VerifiedDownloadRequest {
    pub fn new(mirrors: Vec<MirrorSource>, destination: PathBuf) -> Self {
        Self {
            mirrors,
            destination,
            cancellation: CancellationToken::default(),
            cancel_cleanup: CancelCleanup::RemoveStaging,
            context: RequestContext::default(),
            expected_bytes: None,
            expected_sha256: None,
            pieces: None,
            mirror_attempt_timeout: DEFAULT_MIRROR_ATTEMPT_TIMEOUT,
            max_concurrent_mirrors: MAX_CONCURRENT_MIRROR_ATTEMPTS,
            min_stripe_bytes: DEFAULT_MIN_STRIPE_BYTES,
            pacer: None,
            pool: None,
        }
    }

    /// Builds a request from one parsed Metalink 4 file entry. The metalink
    /// file name is deliberately *not* joined onto the destination here: the
    /// caller decides where bytes land.
    pub fn from_metalink_file(file: &MetalinkFile, destination: PathBuf) -> Self {
        let mirrors = file
            .mirrors_by_priority()
            .into_iter()
            .map(|url| MirrorSource {
                url: url.url.clone(),
                priority: url.priority.unwrap_or(LOWEST_PRIORITY),
                location: url.location.clone(),
            })
            .collect();
        Self {
            expected_bytes: file.size,
            expected_sha256: file.expected_sha256().map(str::to_owned),
            pieces: file.pieces.clone(),
            ..Self::new(mirrors, destination)
        }
    }
}

impl VerifiedDownloadRequest {
    /// The trusted identity of this request's content, if it has one.
    ///
    /// Piece hashes take precedence over a whole-file digest because they are
    /// the stronger construction: they localize damage, and a request carrying
    /// both is still fundamentally piece-identified.
    pub fn content_id(&self) -> Option<ContentId> {
        if let Some(pieces) = &self.pieces {
            return Some(ContentId::from_piece_map(pieces));
        }
        self.expected_sha256
            .as_deref()
            .and_then(ContentId::from_expected_sha256)
    }
}

/// The trusted check the cache runs before reuse: exactly the digests this
/// request carries, applied to the cached file.
struct RequestCheck<'a> {
    pieces: Option<&'a PieceMap>,
    expected_sha256: Option<&'a str>,
}

impl TrustedCheck for RequestCheck<'_> {
    fn verify(&self, path: &Path) -> io::Result<bool> {
        if let Some(pieces) = self.pieces
            && !pieces.verify_file(path)?.is_complete()
        {
            return Ok(false);
        }
        if let Some(expected) = self.expected_sha256
            && !sha256_file(path)?.eq_ignore_ascii_case(expected)
        {
            return Ok(false);
        }
        Ok(true)
    }
}

/// A verified download that may complete from the bounded cache instead of the
/// network.
///
/// A cache hit is reuse, not throughput. The result's [`VerifiedDownload::source`]
/// says where the bytes came from, and callers that report rates must honour it.
///
/// The cache is optional at every point and fatal at none: a miss, a failed
/// check, an unreadable store or a refused insertion all fall through to the
/// unchanged mirror path.
pub fn download_verified_cached(
    request: VerifiedDownloadRequest,
    cache: &mut ContentCache,
) -> Result<VerifiedDownload, VerifiedDownloadError> {
    download_verified_shared(request, cache, &[])
}

/// As [`download_verified_cached`], asking paired peers in order after the
/// local cache misses and before any mirror is contacted.
///
/// Peers are asked only for content with a trusted identity, and never for
/// more than the size the request declares. Their bytes are checked against
/// this request's own digests before publication; a peer whose bytes fail is
/// reported `Corrupt` and not asked again. Bytes from a peer are not inserted
/// into the cache, because the sender's provenance cannot be verified here.
/// Peer retrieval is sequential and is not acceleration.
pub fn download_verified_shared(
    request: VerifiedDownloadRequest,
    cache: &mut ContentCache,
    peers: &[&dyn PeerSource],
) -> Result<VerifiedDownload, VerifiedDownloadError> {
    let id = request.content_id();
    if let Some(id) = &id
        && let Some(result) = reuse_from_cache(&request, cache, id)?
    {
        return Ok(result);
    }

    let mut peer_reports: Vec<PeerReport> = peers
        .iter()
        .map(|peer| PeerReport {
            fingerprint: peer.fingerprint(),
            outcome: PeerOutcome::Unused,
        })
        .collect();
    if let Some(id) = &id {
        let ceiling = declared_size(&request).unwrap_or(cache.config().max_entry_bytes);
        for (index, peer) in peers.iter().enumerate() {
            peer_reports[index].outcome = match fetch_from_peer(&request, *peer, id, ceiling)? {
                PeerAttempt::Published(mut result) => {
                    peer_reports[index].outcome = PeerOutcome::Delivered;
                    result.peers = peer_reports;
                    return Ok(*result);
                }
                PeerAttempt::Unavailable => PeerOutcome::Unavailable,
                PeerAttempt::Corrupt => PeerOutcome::Corrupt,
            };
        }
    }

    let mut result = download_verified(request.clone())?;
    insert_into_cache(&request, cache, &result);
    result.peers = peer_reports;
    Ok(result)
}

fn reuse_from_cache(
    request: &VerifiedDownloadRequest,
    cache: &mut ContentCache,
    id: &ContentId,
) -> Result<Option<VerifiedDownload>, VerifiedDownloadError> {
    if request.destination.exists() {
        return Err(VerifiedDownloadError::DestinationExists {
            destination: request.destination.clone(),
            staging: None,
        });
    }
    let check = RequestCheck {
        pieces: request.pieces.as_ref(),
        expected_sha256: request.expected_sha256.as_deref(),
    };
    // A cache that cannot be read is not a download failure.
    let Ok(acquired) = cache.acquire_verified(id, &check) else {
        return Ok(None);
    };
    let Acquired::Hit(cached) = acquired else {
        return Ok(None);
    };

    let published = publish_from_cache(request, &cached);
    cache.release(id);
    published
}

/// The size the request's trusted metadata declares, if any.
fn declared_size(request: &VerifiedDownloadRequest) -> Option<u64> {
    request
        .pieces
        .as_ref()
        .map(PieceMap::total_size)
        .or(request.expected_bytes)
}

enum PeerAttempt {
    Published(Box<VerifiedDownload>),
    Unavailable,
    Corrupt,
}

/// Asks one peer. Its bytes land in staging on the destination volume and are
/// published only after they pass this request's own trusted check.
fn fetch_from_peer(
    request: &VerifiedDownloadRequest,
    peer: &dyn PeerSource,
    id: &ContentId,
    ceiling: u64,
) -> Result<PeerAttempt, VerifiedDownloadError> {
    if request.destination.exists() {
        return Err(VerifiedDownloadError::DestinationExists {
            destination: request.destination.clone(),
            staging: None,
        });
    }
    let key = source_key_with_context("fetchpath:peer", &request.context.fingerprint());
    let Ok(store) = CheckpointStore::new(&request.destination, &key) else {
        return Ok(PeerAttempt::Unavailable);
    };
    match store.reset() {
        Ok(file) => drop(file),
        Err(_) => return Ok(PeerAttempt::Unavailable),
    }
    if !matches!(peer.fetch(id, ceiling, store.staging()), Ok(true)) {
        let _ = store.remove_all();
        return Ok(PeerAttempt::Unavailable);
    }
    let check = RequestCheck {
        pieces: request.pieces.as_ref(),
        expected_sha256: request.expected_sha256.as_deref(),
    };
    if !matches!(check.verify(store.staging()), Ok(true)) {
        let _ = store.remove_all();
        return Ok(PeerAttempt::Corrupt);
    }
    let source = DeliverySource::Peer {
        fingerprint: peer.fingerprint(),
    };
    Ok(
        match publish_staged(request, store, key, "fetchpath:peer", source)? {
            Some(result) => PeerAttempt::Published(Box::new(result)),
            None => PeerAttempt::Unavailable,
        },
    )
}

fn publish_from_cache(
    request: &VerifiedDownloadRequest,
    cached: &Path,
) -> Result<Option<VerifiedDownload>, VerifiedDownloadError> {
    let key = source_key_with_context("fetchpath:cache", &request.context.fingerprint());
    let Ok(store) = CheckpointStore::new(&request.destination, &key) else {
        return Ok(None);
    };
    // Stage a copy on the destination volume, then publish through the same
    // create-only fence the network path uses.
    match store.reset() {
        Ok(file) => drop(file),
        Err(_) => return Ok(None),
    }
    if std::fs::copy(cached, store.staging()).is_err() {
        let _ = store.remove_all();
        return Ok(None);
    }
    publish_staged(
        request,
        store,
        key,
        "fetchpath:cache",
        DeliverySource::LocalCache,
    )
}

/// Publishes already-verified staged bytes through the create-only fence.
fn publish_staged(
    request: &VerifiedDownloadRequest,
    store: CheckpointStore,
    key: String,
    label: &str,
    source: DeliverySource,
) -> Result<Option<VerifiedDownload>, VerifiedDownloadError> {
    let (Ok(observed), Ok(total)) = (
        sha256_file(store.staging()),
        std::fs::metadata(store.staging()).map(|meta| meta.len()),
    ) else {
        let _ = store.remove_all();
        return Ok(None);
    };

    let verification = match (&request.pieces, &request.expected_sha256) {
        (Some(_), _) => VerificationLevel::PieceHashes,
        (None, Some(_)) => VerificationLevel::FinalHashOnly,
        (None, None) => VerificationLevel::Unverified,
    };

    let published = publish(request, &store, label, key, total, observed, &NoFaults)?;

    Ok(Some(VerifiedDownload {
        destination: published.destination,
        bytes: published.bytes,
        observed_sha256: published.observed_sha256,
        verification,
        source,
        repaired_pieces: Vec::new(),
        conservative_restarts: 0,
        mirrors: reports(&build_mirrors(&request.mirrors)),
        peers: Vec::new(),
        staging_cleanup_pending: published.staging_cleanup_pending,
    }))
}

/// Inserts a completed download. Failing to cache is never a download failure.
fn insert_into_cache(
    request: &VerifiedDownloadRequest,
    cache: &mut ContentCache,
    result: &VerifiedDownload,
) {
    if result.source != DeliverySource::Network {
        return;
    }
    let verification = match result.verification {
        VerificationLevel::PieceHashes => CachedVerification::PieceHashes,
        VerificationLevel::FinalHashOnly => CachedVerification::FinalHashOnly,
        // Not eligible: nothing trusted identifies these bytes.
        VerificationLevel::Unverified => return,
    };
    let Some(id) = request.content_id() else {
        return;
    };
    // Provenance is read from the original mirror URLs, not from the report's
    // redacted copy: EVERY mirror that contributed bytes (delivered or repaired)
    // must be a public, credential-free URL without query, fragment, or userinfo.
    let contributors: Vec<&MirrorReport> = result
        .mirrors
        .iter()
        .filter(|report| {
            report.bytes_delivered > 0
                || matches!(
                    report.outcome,
                    MirrorOutcome::Delivered | MirrorOutcome::Repaired
                )
        })
        .collect();
    let delivered_from_public_url = !contributors.is_empty()
        && contributors.iter().all(|report| {
            request
                .mirrors
                .get(report.mirror_index)
                .is_some_and(|mirror| is_public_mirror_url(&mirror.url))
        });
    let provenance = if request.context.is_credential_free() && delivered_from_public_url {
        Provenance::Public
    } else {
        Provenance::Credentialed
    };
    let _ = cache.insert(&id, &result.destination, verification, provenance);
}

fn is_public_mirror_url(url: &str) -> bool {
    if url.contains(['?', '#']) {
        return false;
    }
    let authority = url.split_once("://").map_or("", |(_, rest)| {
        rest.split(['/', '?', '#']).next().unwrap_or("")
    });
    !authority.contains('@')
}

/// Publishes a checksum-verified file job from the local cache (FP-032).
///
/// `None` means the job downloads as usual: no checksum, no entry, an
/// unreadable store, bytes that fail the check (they are evicted) or a
/// publication that could not complete. The cache is never a reason to fail.
pub(crate) fn reuse_for_file(
    request: &DownloadRequest,
    cache: &mut ContentCache,
) -> Option<crate::DownloadedFile> {
    let id = ContentId::from_expected_sha256(request.expected_sha256.as_deref()?)?;
    let mut verified = VerifiedDownloadRequest::new(
        vec![MirrorSource::new(request.url.clone())],
        request.destination.clone(),
    );
    verified.cancellation = request.cancellation.clone();
    verified.cancel_cleanup = request.cancel_cleanup;
    verified.context = request.context.clone();
    verified.expected_sha256 = request.expected_sha256.clone();
    let done = reuse_from_cache(&verified, cache, &id).ok()??;
    Some(crate::DownloadedFile {
        destination: done.destination,
        bytes: done.bytes,
        observed_sha256: done.observed_sha256,
        staging_cleanup_pending: done.staging_cleanup_pending,
    })
}

/// Publishes a checksum-verified file job from the first paired device that
/// has it (FP-034). Their bytes are checked against the job's own checksum
/// before publication and are not cached: the sender's provenance cannot be
/// checked here. `None` means the job downloads as usual.
pub(crate) fn fetch_file_from_peers(
    request: &DownloadRequest,
    peers: &[std::sync::Arc<dyn PeerSource + Send + Sync>],
    ceiling: u64,
) -> Option<(crate::DownloadedFile, [u8; 32])> {
    let id = ContentId::from_expected_sha256(request.expected_sha256.as_deref()?)?;
    let mut verified = VerifiedDownloadRequest::new(
        vec![MirrorSource::new(request.url.clone())],
        request.destination.clone(),
    );
    verified.cancellation = request.cancellation.clone();
    verified.cancel_cleanup = request.cancel_cleanup;
    verified.context = request.context.clone();
    verified.expected_sha256 = request.expected_sha256.clone();
    for peer in peers {
        if request.cancellation.is_cancelled() {
            return None;
        }
        if let Ok(PeerAttempt::Published(done)) =
            fetch_from_peer(&verified, peer.as_ref(), &id, ceiling)
        {
            return Some((
                crate::DownloadedFile {
                    destination: done.destination,
                    bytes: done.bytes,
                    observed_sha256: done.observed_sha256,
                    staging_cleanup_pending: done.staging_cleanup_pending,
                },
                peer.fingerprint(),
            ));
        }
    }
    None
}

/// Remembers a file a checksum-verified job just published from the network.
/// It is shareable with paired devices only when nothing private reached the
/// request: no cookies or referrer, no query or fragment, no user name.
pub(crate) fn remember_file(request: &DownloadRequest, published: &Path, cache: &mut ContentCache) {
    let Some(id) = request
        .expected_sha256
        .as_deref()
        .and_then(ContentId::from_expected_sha256)
    else {
        return;
    };
    let authority = request.url.split_once("://").map_or("", |(_, rest)| {
        rest.split(['/', '?', '#']).next().unwrap_or("")
    });
    let public = request.context.is_credential_free()
        && !request.url.contains(['?', '#'])
        && !authority.contains('@');
    let provenance = if public {
        Provenance::Public
    } else {
        Provenance::Credentialed
    };
    let _ = cache.insert(
        &id,
        published,
        CachedVerification::FinalHashOnly,
        provenance,
    );
}

/// Downloads one representation from a mirror list, verifying it against
/// trusted digests and repairing selectively where piece hashes allow it.
pub fn download_verified(
    request: VerifiedDownloadRequest,
) -> Result<VerifiedDownload, VerifiedDownloadError> {
    download_verified_with_faults(request, &NoFaults)
}

pub fn download_verified_with_faults(
    request: VerifiedDownloadRequest,
    faults: &dyn FaultInjector,
) -> Result<VerifiedDownload, VerifiedDownloadError> {
    let mut mirrors = build_mirrors(&request.mirrors);
    if mirrors.iter().all(|mirror| mirror.disabled) {
        return Err(VerifiedDownloadError::NoUsableMirror);
    }
    if request.destination.exists() {
        return Err(VerifiedDownloadError::DestinationExists {
            destination: request.destination.clone(),
            staging: None,
        });
    }

    let fingerprint = request.context.fingerprint();
    let anchor = mirrors
        .iter()
        .find(|mirror| !mirror.disabled)
        .expect("at least one usable mirror");
    let key = source_key_with_context(&anchor.url, &fingerprint);
    let store = CheckpointStore::new(&request.destination, &key).map_err(|error| {
        if error.kind() == io::ErrorKind::InvalidInput {
            VerifiedDownloadError::InvalidDestination(request.destination.clone())
        } else {
            VerifiedDownloadError::Storage {
                path: request.destination.clone(),
                detail: error.to_string(),
                staging: None,
            }
        }
    })?;

    let expected_total = request
        .pieces
        .as_ref()
        .map(PieceMap::total_size)
        .or(request.expected_bytes);
    let mut conservative_restarts = 0_u32;
    let mut detail = "no mirror was attempted".to_owned();

    // Concurrent multi-mirror striping on the unified extent planner (FP-153).
    // Never mixes bytes across distinct mirrors unless a trusted digest
    // (PieceMap or whole-file expected_sha256) validates the assembled result.
    let has_trusted_digest = request.pieces.is_some() || request.expected_sha256.is_some();
    let usable_mirrors = mirrors.iter().filter(|m| !m.disabled).count();
    let max_workers = request
        .max_concurrent_mirrors
        .clamp(1, MAX_CONCURRENT_MIRROR_ATTEMPTS);
    if has_trusted_digest
        && usable_mirrors >= 2
        && max_workers >= 2
        && let Some(total) = expected_total
        && total >= request.min_stripe_bytes
        && total > 0
    {
        match run_concurrent_striping(
            &request,
            &store,
            &mut mirrors,
            total,
            max_workers,
            &key,
            faults,
        )? {
            StripeOutcome::Published(done) => return Ok(*done),
            StripeOutcome::ConservativeRestart { reason } => {
                detail = reason;
                conservative_restarts += 1;
            }
            StripeOutcome::FallbackSequential { reason } => {
                detail = reason;
            }
        }
    }

    for _attempt in 0..MAX_WHOLE_FILE_ATTEMPTS {
        if request.cancellation.is_cancelled() {
            return Err(cancelled(&request, &store));
        }
        let Some(selected) = best_mirror(&mirrors) else {
            break;
        };
        let mut file = store.reset().map_err(|error| storage(&store, error))?;
        request.cancellation.set_received(0);
        mirrors[selected].attempts += 1;

        let delivered =
            match fetch_whole_file(&request, &store, &mut file, &mirrors[selected], faults) {
                Err(failure) => {
                    detail = failure.to_string();
                    if let MirrorFailure::Cancelled = failure {
                        return Err(cancelled(&request, &store));
                    }
                    if let MirrorFailure::Storage(error) = failure {
                        return Err(storage(&store, error));
                    }
                    mirrors[selected].record(&failure);
                    continue;
                }
                Ok(received) => {
                    mirrors[selected].bytes_delivered = received;
                    if expected_total.is_some_and(|total| total != received) {
                        detail = format!(
                            "mirror delivered {received} bytes where {} were declared",
                            expected_total.unwrap_or_default()
                        );
                        mirrors[selected].record(&MirrorFailure::Protocol(detail.clone()));
                        continue;
                    }
                    received
                }
            };

        store
            .sync_payload(&mut file, faults)
            .map_err(|error| storage(&store, error))?;

        // Trusted piece hashes: localize the damage and repair exactly it.
        let mut repaired: Vec<usize> = Vec::new();
        if let Some(map) = request.pieces.as_ref() {
            match repair_with_pieces(
                &request,
                &store,
                &mut file,
                map,
                &mut mirrors,
                selected,
                faults,
                &mut repaired,
            )? {
                Ok(()) => {}
                Err(reason) => {
                    detail = reason;
                    mirrors[selected].record(&MirrorFailure::Corrupt(detail.clone()));
                    continue;
                }
            }
            store
                .sync_payload(&mut file, faults)
                .map_err(|error| storage(&store, error))?;
        }

        drop(file);
        let observed = sha256_file(store.staging()).map_err(|error| storage(&store, error))?;

        // A whole-file digest is still checked when one exists, but on its own
        // it localizes nothing: a mismatch is a conservative restart, never a
        // repair.
        if let Some(expected) = request.expected_sha256.as_deref()
            && !expected.eq_ignore_ascii_case(&observed)
        {
            detail = if request.pieces.is_some() {
                "every piece matched but the whole-file digest did not".to_owned()
            } else {
                "the whole-file digest did not match and no piece map localizes the damage"
                    .to_owned()
            };
            conservative_restarts += 1;
            mirrors[selected].record(&MirrorFailure::Corrupt(detail.clone()));
            continue;
        }

        let verification = match (&request.pieces, &request.expected_sha256) {
            (Some(_), _) => VerificationLevel::PieceHashes,
            (None, Some(_)) => VerificationLevel::FinalHashOnly,
            (None, None) => VerificationLevel::Unverified,
        };
        repaired.sort_unstable();
        repaired.dedup();
        debug_assert!(repaired.is_empty() || verification == VerificationLevel::PieceHashes);

        let total = expected_total.unwrap_or(delivered);
        let published = publish(
            &request,
            &store,
            &mirrors[selected].url.clone(),
            key,
            total,
            observed,
            faults,
        )?;
        if mirrors[selected].corrupt_observations == 0 {
            mirrors[selected].outcome = MirrorOutcome::Delivered;
        }
        return Ok(VerifiedDownload {
            destination: published.destination,
            bytes: published.bytes,
            observed_sha256: published.observed_sha256,
            verification,
            source: DeliverySource::Network,
            repaired_pieces: repaired,
            conservative_restarts,
            mirrors: reports(&mirrors),
            peers: Vec::new(),
            staging_cleanup_pending: published.staging_cleanup_pending,
        });
    }

    let _ = store.remove_all();
    let staging = store
        .staging()
        .exists()
        .then(|| store.staging().to_path_buf());
    let verified_bytes_arrived = mirrors
        .iter()
        .any(|mirror| mirror.corrupt_observations > 0 || mirror.bytes_delivered > 0);
    Err(if verified_bytes_arrived {
        VerifiedDownloadError::VerificationFailed {
            detail,
            mirrors: reports(&mirrors),
            staging,
        }
    } else {
        VerifiedDownloadError::MirrorsExhausted {
            detail,
            mirrors: reports(&mirrors),
            staging,
        }
    })
}

// ---------------------------------------------------------------------------
// Mirror health
// ---------------------------------------------------------------------------

struct Mirror {
    index: usize,
    url: String,
    redacted_url: String,
    priority: u32,
    attempts: u32,
    bytes_delivered: u64,
    corrupt_observations: u32,
    slow_observations: u32,
    offline_observations: u32,
    protocol_failures: u32,
    disabled: bool,
    outcome: MirrorOutcome,
}

impl Mirror {
    /// Measured behavior outranks advisory priority: a corrupt mirror sinks
    /// furthest, then offline, then slow, then merely unhelpful.
    fn penalty(&self) -> u32 {
        self.corrupt_observations * 8
            + self.offline_observations * 4
            + self.slow_observations * 2
            + self.protocol_failures
    }

    fn record(&mut self, failure: &MirrorFailure) {
        match failure {
            MirrorFailure::Corrupt(_) => {
                self.corrupt_observations += 1;
                self.outcome = MirrorOutcome::Corrupt;
            }
            MirrorFailure::Slow(_) => {
                self.slow_observations += 1;
                self.outcome = MirrorOutcome::Slow;
            }
            MirrorFailure::Offline(_) => {
                self.offline_observations += 1;
                self.outcome = MirrorOutcome::Offline;
            }
            MirrorFailure::Protocol(_) => {
                self.protocol_failures += 1;
                self.outcome = MirrorOutcome::ProtocolFailure;
            }
            MirrorFailure::Cancelled | MirrorFailure::Storage(_) => return,
        }
        // Two strikes of the same kind, or any two strikes at all, take a
        // mirror out of rotation so no loop can spin on it.
        if self.penalty() >= 8 || self.attempts >= 3 {
            self.disabled = true;
        }
    }

    fn report(&self) -> MirrorReport {
        MirrorReport {
            mirror_index: self.index,
            redacted_url: self.redacted_url.clone(),
            priority: self.priority,
            attempts: self.attempts,
            bytes_delivered: self.bytes_delivered,
            corrupt_observations: self.corrupt_observations,
            slow_observations: self.slow_observations,
            offline_observations: self.offline_observations,
            protocol_failures: self.protocol_failures,
            deprioritised: self.penalty() > 0,
            outcome: self.outcome,
        }
    }
}

fn build_mirrors(sources: &[MirrorSource]) -> Vec<Mirror> {
    let mut mirrors: Vec<Mirror> = sources
        .iter()
        .take(MAX_MIRRORS)
        .enumerate()
        .map(|(index, source)| {
            let supported = source.url.starts_with("http://") || source.url.starts_with("https://");
            Mirror {
                index,
                url: source.url.clone(),
                redacted_url: redact(&source.url),
                priority: source.priority,
                attempts: 0,
                bytes_delivered: 0,
                corrupt_observations: 0,
                slow_observations: 0,
                offline_observations: 0,
                protocol_failures: 0,
                disabled: !supported,
                outcome: if supported {
                    MirrorOutcome::Unused
                } else {
                    MirrorOutcome::Unsupported
                },
            }
        })
        .collect();
    mirrors.sort_by_key(|mirror| (mirror.priority, mirror.index));
    mirrors
}

/// Strips any query or fragment, which is where signed-URL credentials live.
fn redact(url: &str) -> String {
    url.split(['?', '#']).next().unwrap_or(url).to_owned()
}

fn best_mirror(mirrors: &[Mirror]) -> Option<usize> {
    mirrors
        .iter()
        .enumerate()
        .filter(|(_, mirror)| !mirror.disabled)
        .min_by_key(|(position, mirror)| (mirror.penalty(), mirror.priority, *position))
        .map(|(position, _)| position)
}

/// Ranks candidates for repairing one piece, preferring any mirror other than
/// the one that produced the bad bytes.
fn repair_candidates(mirrors: &[Mirror], avoid: usize) -> Vec<usize> {
    let mut candidates: Vec<usize> = (0..mirrors.len())
        .filter(|position| !mirrors[*position].disabled && *position != avoid)
        .collect();
    candidates.sort_by_key(|position| {
        (
            mirrors[*position].penalty(),
            mirrors[*position].priority,
            *position,
        )
    });
    // Only fall back to the suspect mirror when nothing else is left.
    if !mirrors[avoid].disabled {
        candidates.push(avoid);
    }
    candidates.truncate(MAX_REPAIR_MIRRORS_PER_PIECE as usize);
    candidates
}

fn reports(mirrors: &[Mirror]) -> Vec<MirrorReport> {
    let mut reports: Vec<MirrorReport> = mirrors.iter().map(Mirror::report).collect();
    reports.sort_by_key(|report| report.mirror_index);
    reports
}

// ---------------------------------------------------------------------------
// Selective repair
// ---------------------------------------------------------------------------

/// Verifies the staged file against the piece map and re-fetches exactly the
/// failing ranges. The outer `Result` is a fatal error; the inner one says the
/// staged file could not be brought into agreement with the trusted pieces.
#[allow(clippy::too_many_arguments)]
fn repair_with_pieces(
    request: &VerifiedDownloadRequest,
    store: &CheckpointStore,
    file: &mut File,
    map: &PieceMap,
    mirrors: &mut [Mirror],
    source: usize,
    faults: &dyn FaultInjector,
    repaired: &mut Vec<usize>,
) -> Result<Result<(), String>, VerifiedDownloadError> {
    let mut verification = map
        .verify_file(store.staging())
        .map_err(|error| storage(store, error))?;
    if verification.observed_size != verification.expected_size {
        return Ok(Err(format!(
            "staged {} bytes where the piece map declares {}",
            verification.observed_size, verification.expected_size
        )));
    }

    if !verification.failed_pieces.is_empty() {
        // The mirror that streamed these bytes served at least one piece that
        // failed a trusted hash. That is measured evidence about this mirror,
        // recorded before any repair is attributed to anyone else.
        mirrors[source].record(&MirrorFailure::Corrupt(format!(
            "{} of {} pieces failed their trusted hash",
            verification.failed_pieces.len(),
            map.piece_count()
        )));
    }

    for _round in 0..MAX_REPAIR_ROUNDS {
        if verification.is_complete() {
            return Ok(Ok(()));
        }
        for piece in verification.failed_pieces.clone() {
            if request.cancellation.is_cancelled() {
                return Err(cancelled(request, store));
            }
            let Some((start, length)) = map.piece_range(piece) else {
                return Ok(Err(format!("piece {piece} is outside the piece map")));
            };
            let mut healed = false;
            for candidate in repair_candidates(mirrors, source) {
                mirrors[candidate].attempts += 1;
                let outcome = fetch_range(
                    request,
                    store,
                    file,
                    &mirrors[candidate],
                    start,
                    length,
                    faults,
                );
                match outcome {
                    Err(MirrorFailure::Cancelled) => return Err(cancelled(request, store)),
                    Err(MirrorFailure::Storage(error)) => {
                        return Err(storage(store, error));
                    }
                    Err(failure) => {
                        mirrors[candidate].record(&failure);
                        continue;
                    }
                    Ok(()) => {}
                }
                store
                    .sync_payload(file, faults)
                    .map_err(|error| storage(store, error))?;
                let matches = staged_piece_matches(map, piece, store.staging())
                    .map_err(|error| storage(store, error))?;
                if matches {
                    mirrors[candidate].bytes_delivered += length;
                    if mirrors[candidate].outcome != MirrorOutcome::Delivered {
                        mirrors[candidate].outcome = MirrorOutcome::Repaired;
                    }
                    repaired.push(piece);
                    healed = true;
                    break;
                }
                mirrors[candidate].record(&MirrorFailure::Corrupt(format!(
                    "piece {piece} failed its trusted hash"
                )));
            }
            if !healed {
                return Ok(Err(format!(
                    "piece {piece} could not be repaired from any mirror"
                )));
            }
        }
        store
            .sync_payload(file, faults)
            .map_err(|error| storage(store, error))?;
        verification = map
            .verify_file(store.staging())
            .map_err(|error| storage(store, error))?;
    }

    if verification.is_complete() {
        Ok(Ok(()))
    } else {
        Ok(Err(format!(
            "{} pieces still fail after {MAX_REPAIR_ROUNDS} repair rounds",
            verification.failed_pieces.len()
        )))
    }
}

/// Hashes one staged piece in place, so repair never has to buffer a whole
/// piece in memory.
fn staged_piece_matches(map: &PieceMap, index: usize, path: &Path) -> io::Result<bool> {
    let Some(((start, length), expected)) = map.piece_range(index).zip(map.piece_hash(index))
    else {
        return Ok(false);
    };
    let mut file = File::open(path)?;
    file.seek(SeekFrom::Start(start))?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0_u8; READ_BUFFER_BYTES];
    let mut remaining = length;
    while remaining > 0 {
        let want = buffer.len().min(remaining as usize);
        let read = file.read(&mut buffer[..want])?;
        if read == 0 {
            return Ok(false);
        }
        hasher.update(&buffer[..read]);
        remaining -= read as u64;
    }
    let digest: [u8; 32] = hasher.finalize().into();
    Ok(&digest == expected)
}

// ---------------------------------------------------------------------------
// Concurrent multi-mirror striping on the unified extent planner (FP-153)
// ---------------------------------------------------------------------------

enum StripeOutcome {
    Published(Box<VerifiedDownload>),
    /// Assembled file failed whole-file verification without a PieceMap;
    /// staging was discarded so the caller restarts conservatively on single mirrors.
    ConservativeRestart {
        reason: String,
    },
    /// Striping could not complete (e.g. mirrors rejected HTTP Range 206);
    /// caller falls back cleanly to single-mirror whole-file transfer.
    FallbackSequential {
        reason: String,
    },
}

#[derive(Clone)]
struct ExtentTask {
    start: u64,
    length: u64,
    piece_index: Option<usize>,
    piece_hash: Option<[u8; 32]>,
    was_corrupted: bool,
    attempts: u32,
    failed_mirrors: Vec<usize>,
}

struct StripeState {
    pending: VecDeque<ExtentTask>,
    mirrors: Vec<Mirror>,
    active_per_mirror: Vec<usize>,
    completed_extents: usize,
    total_extents: usize,
    repaired_pieces: Vec<usize>,
    aborted: Option<VerifiedDownloadError>,
    fallback_reason: Option<String>,
}

impl StripeState {
    fn pick_task_and_mirror(&mut self) -> Option<(ExtentTask, usize)> {
        if self.aborted.is_some() || self.fallback_reason.is_some() {
            return None;
        }
        let task = self.pending.pop_front()?;
        let chosen = self
            .mirrors
            .iter()
            .enumerate()
            .filter(|(idx, mirror)| !mirror.disabled && !task.failed_mirrors.contains(idx))
            .min_by_key(|(idx, mirror)| {
                (
                    mirror.penalty(),
                    self.active_per_mirror[*idx],
                    mirror.priority,
                    *idx,
                )
            })
            .map(|(idx, _)| idx);
        if let Some(mirror_idx) = chosen {
            self.active_per_mirror[mirror_idx] += 1;
            self.mirrors[mirror_idx].attempts += 1;
            return Some((task, mirror_idx));
        }
        // No non-failed mirror can serve this extent; put it back and trigger fallback/exhaustion.
        self.pending.push_front(task);
        self.fallback_reason
            .get_or_insert_with(|| "no eligible mirror remained for extent".into());
        None
    }
}

fn build_stripe_tasks(
    request: &VerifiedDownloadRequest,
    total: u64,
    workers: usize,
) -> Vec<ExtentTask> {
    if let Some(map) = request.pieces.as_ref() {
        let mut tasks = Vec::with_capacity(map.piece_count());
        for piece in 0..map.piece_count() {
            if let (Some((start, length)), Some(hash)) =
                (map.piece_range(piece), map.piece_hash(piece))
            {
                tasks.push(ExtentTask {
                    start,
                    length,
                    piece_index: Some(piece),
                    piece_hash: Some(*hash),
                    was_corrupted: false,
                    attempts: 0,
                    failed_mirrors: Vec::new(),
                });
            }
        }
        return tasks;
    }

    // FinalHashOnly striping: divide `[0, total)` into bounded extents across
    // active mirror workers (64 KiB .. 1 MiB).
    let target_slices = (workers * 4).max(2) as u64;
    let slice_len = total.div_ceil(target_slices).clamp(64 * 1024, 1024 * 1024);
    let mut tasks = Vec::new();
    let mut cursor = 0_u64;
    while cursor < total {
        let len = slice_len.min(total - cursor);
        tasks.push(ExtentTask {
            start: cursor,
            length: len,
            piece_index: None,
            piece_hash: None,
            was_corrupted: false,
            attempts: 0,
            failed_mirrors: Vec::new(),
        });
        cursor += len;
    }
    tasks
}

#[allow(clippy::too_many_arguments)]
fn run_concurrent_striping(
    request: &VerifiedDownloadRequest,
    store: &CheckpointStore,
    mirrors: &mut Vec<Mirror>,
    total: u64,
    max_workers: usize,
    key: &str,
    faults: &dyn FaultInjector,
) -> Result<StripeOutcome, VerifiedDownloadError> {
    let tasks = build_stripe_tasks(request, total, max_workers);
    if tasks.len() < 2 {
        return Ok(StripeOutcome::FallbackSequential {
            reason: "single extent does not require concurrent striping".into(),
        });
    }

    let mut file = store.reset().map_err(|error| storage(store, error))?;
    let _ = fetchpath_storage::set_sparse(&file, true);
    request.cancellation.set_total(Some(total));
    request.cancellation.set_received(0);

    let usable = mirrors.iter().filter(|m| !m.disabled).count();
    let worker_count = usable.min(max_workers).min(tasks.len()).max(1);
    let total_extents = tasks.len();
    let received_bytes = AtomicU64::new(0);
    let taken_mirrors = std::mem::take(mirrors);
    let mirror_count = taken_mirrors.len();
    let shared = Mutex::new(StripeState {
        pending: VecDeque::from(tasks),
        mirrors: taken_mirrors,
        active_per_mirror: vec![0; mirror_count],
        completed_extents: 0,
        total_extents,
        repaired_pieces: Vec::new(),
        aborted: None,
        fallback_reason: None,
    });

    let file_ref = &file;
    let received_ref = &received_bytes;
    let shared_ref = &shared;

    std::thread::scope(|scope| {
        for _ in 0..worker_count {
            scope.spawn(move || {
                loop {
                    if request.cancellation.is_cancelled() {
                        let mut state = shared_ref.lock().unwrap();
                        if state.aborted.is_none() {
                            state.aborted = Some(cancelled(request, store));
                        }
                        break;
                    }
                    let next = {
                        let mut state = shared_ref.lock().unwrap();
                        match state.pick_task_and_mirror() {
                            Some((task, idx)) => {
                                let url = state.mirrors[idx].url.clone();
                                Some((task, idx, url))
                            }
                            None => None,
                        }
                    };
                    let Some((mut task, mirror_idx, mirror_url)) = next else {
                        break;
                    };

                    let mut hasher = task.piece_hash.is_some().then(Sha256::new);
                    let mut extent_written = 0_u64;
                    let outcome = perform_url(
                        request,
                        &mirror_url,
                        Some((task.start, task.length)),
                        false,
                        &mut |offset, data| {
                            store.write_payload_at(file_ref, offset, data, faults)?;
                            if let Some(h) = hasher.as_mut() {
                                h.update(data);
                            }
                            extent_written += data.len() as u64;
                            let total_now = received_ref
                                .fetch_add(data.len() as u64, Ordering::Relaxed)
                                + data.len() as u64;
                            request.cancellation.set_received(total_now.min(total));
                            Ok(())
                        },
                    );

                    let mut state = shared_ref.lock().unwrap();
                    state.active_per_mirror[mirror_idx] =
                        state.active_per_mirror[mirror_idx].saturating_sub(1);

                    match outcome {
                        Err(MirrorFailure::Cancelled) => {
                            if state.aborted.is_none() {
                                state.aborted = Some(cancelled(request, store));
                            }
                            break;
                        }
                        Err(MirrorFailure::Storage(error)) => {
                            if state.aborted.is_none() {
                                state.aborted = Some(storage(store, error));
                            }
                            break;
                        }
                        Err(failure) => {
                            if extent_written > 0 {
                                let _ = received_ref.try_update(
                                    Ordering::Relaxed,
                                    Ordering::Relaxed,
                                    |cur| Some(cur.saturating_sub(extent_written)),
                                );
                            }
                            let is_range_rejected = matches!(
                                &failure,
                                MirrorFailure::Protocol(msg)
                                    if msg.contains("byte range needs 206")
                            );
                            state.mirrors[mirror_idx].record(&failure);
                            task.attempts += 1;
                            task.failed_mirrors.push(mirror_idx);
                            let remaining_candidates = state
                                .mirrors
                                .iter()
                                .enumerate()
                                .any(|(i, m)| !m.disabled && !task.failed_mirrors.contains(&i));
                            if remaining_candidates
                                && task.attempts <= MAX_REPAIR_MIRRORS_PER_PIECE + 2
                            {
                                state.pending.push_front(task);
                            } else if is_range_rejected {
                                state.fallback_reason =
                                    Some("mirrors rejected byte-range striping".into());
                                break;
                            } else {
                                state.fallback_reason = Some(failure.to_string());
                                break;
                            }
                        }
                        Ok(()) => {
                            let piece_ok = match (hasher, task.piece_hash) {
                                (Some(h), Some(expected)) => {
                                    let digest: [u8; 32] = h.finalize().into();
                                    digest == expected
                                }
                                _ => true,
                            };
                            if !piece_ok {
                                let _ = received_ref.try_update(
                                    Ordering::Relaxed,
                                    Ordering::Relaxed,
                                    |cur| Some(cur.saturating_sub(extent_written)),
                                );
                                state.mirrors[mirror_idx].record(&MirrorFailure::Corrupt(format!(
                                    "piece {} failed its trusted hash during striping",
                                    task.piece_index.unwrap_or_default()
                                )));
                                task.was_corrupted = true;
                                task.attempts += 1;
                                task.failed_mirrors.push(mirror_idx);
                                let can_retry =
                                    state.mirrors.iter().enumerate().any(|(i, m)| {
                                        !m.disabled && !task.failed_mirrors.contains(&i)
                                    });
                                if can_retry && task.attempts <= MAX_REPAIR_MIRRORS_PER_PIECE + 2 {
                                    state.pending.push_front(task);
                                } else {
                                    state.fallback_reason = Some(format!(
                                        "piece {} failed verification across mirrors",
                                        task.piece_index.unwrap_or_default()
                                    ));
                                    break;
                                }
                            } else {
                                state.mirrors[mirror_idx].bytes_delivered += task.length;
                                if task.was_corrupted {
                                    if let Some(piece) = task.piece_index {
                                        state.repaired_pieces.push(piece);
                                    }
                                    if state.mirrors[mirror_idx].outcome != MirrorOutcome::Corrupt {
                                        state.mirrors[mirror_idx].outcome = MirrorOutcome::Repaired;
                                    }
                                } else if state.mirrors[mirror_idx].outcome == MirrorOutcome::Unused
                                {
                                    state.mirrors[mirror_idx].outcome = MirrorOutcome::Delivered;
                                }
                                state.completed_extents += 1;
                            }
                        }
                    }
                }
            });
        }
    });

    let state = shared.into_inner().unwrap();
    *mirrors = state.mirrors;

    if let Some(err) = state.aborted {
        return Err(err);
    }
    if state.completed_extents != state.total_extents {
        return Ok(StripeOutcome::FallbackSequential {
            reason: state
                .fallback_reason
                .unwrap_or_else(|| "concurrent multi-mirror striping incomplete".into()),
        });
    }

    let _ = fetchpath_storage::set_sparse(&file, false);
    store
        .sync_payload(&mut file, faults)
        .map_err(|error| storage(store, error))?;
    drop(file);

    if let Some(map) = request.pieces.as_ref() {
        let verification = map
            .verify_file(store.staging())
            .map_err(|error| storage(store, error))?;
        if !verification.is_complete() {
            return Ok(StripeOutcome::FallbackSequential {
                reason: format!(
                    "{} pieces failed post-stripe verification",
                    verification.failed_pieces.len()
                ),
            });
        }
    }

    let observed = sha256_file(store.staging()).map_err(|error| storage(store, error))?;
    if let Some(expected) = request.expected_sha256.as_deref()
        && !expected.eq_ignore_ascii_case(&observed)
    {
        if request.pieces.is_some() {
            return Ok(StripeOutcome::FallbackSequential {
                reason: "every piece matched but the whole-file digest did not".into(),
            });
        }
        // FinalHashOnly: no piece map localizes which mirror sent bad bytes.
        // Discard staging, claim zero repairs, and restart conservatively on
        // individual mirrors to isolate the corrupt source.
        for mirror in mirrors.iter_mut() {
            if mirror.bytes_delivered > 0 {
                mirror.bytes_delivered = 0;
                if mirror.outcome == MirrorOutcome::Delivered {
                    mirror.outcome = MirrorOutcome::Unused;
                }
            }
        }
        return Ok(StripeOutcome::ConservativeRestart {
            reason: "the whole-file digest did not match after multi-mirror striping and no piece map localizes the damage".into(),
        });
    }

    let verification = match (&request.pieces, &request.expected_sha256) {
        (Some(_), _) => VerificationLevel::PieceHashes,
        (None, Some(_)) => VerificationLevel::FinalHashOnly,
        (None, None) => VerificationLevel::Unverified,
    };
    let mut repaired = state.repaired_pieces;
    repaired.sort_unstable();
    repaired.dedup();
    debug_assert!(repaired.is_empty() || verification == VerificationLevel::PieceHashes);

    let anchor_url = mirrors
        .iter()
        .find(|m| {
            matches!(
                m.outcome,
                MirrorOutcome::Delivered | MirrorOutcome::Repaired
            )
        })
        .or_else(|| mirrors.first())
        .map_or("", |m| m.url.as_str())
        .to_owned();
    let published = publish(
        request,
        store,
        &anchor_url,
        key.to_owned(),
        total,
        observed,
        faults,
    )?;

    Ok(StripeOutcome::Published(Box::new(VerifiedDownload {
        destination: published.destination,
        bytes: published.bytes,
        observed_sha256: published.observed_sha256,
        verification,
        source: DeliverySource::Network,
        repaired_pieces: repaired,
        conservative_restarts: 0,
        mirrors: reports(mirrors),
        peers: Vec::new(),
        staging_cleanup_pending: published.staging_cleanup_pending,
    })))
}

// ---------------------------------------------------------------------------
// Transport
// ---------------------------------------------------------------------------

enum MirrorFailure {
    Offline(String),
    Slow(String),
    Protocol(String),
    Corrupt(String),
    Cancelled,
    Storage(io::Error),
}

impl std::fmt::Display for MirrorFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Offline(detail) => write!(f, "mirror offline: {detail}"),
            Self::Slow(detail) => write!(f, "mirror too slow: {detail}"),
            Self::Protocol(detail) => write!(f, "mirror protocol failure: {detail}"),
            Self::Corrupt(detail) => write!(f, "mirror served unverifiable bytes: {detail}"),
            Self::Cancelled => write!(f, "cancelled"),
            Self::Storage(error) => write!(f, "storage failure: {error}"),
        }
    }
}

fn fetch_whole_file(
    request: &VerifiedDownloadRequest,
    store: &CheckpointStore,
    file: &mut File,
    mirror: &Mirror,
    faults: &dyn FaultInjector,
) -> Result<u64, MirrorFailure> {
    // Piece hashes let a hopeless mirror be abandoned before the whole file
    // arrives, rather than after.
    let map = request.pieces.as_ref();
    let mut verifier = map.map(PieceMap::streaming_verifier);
    let abort_after = map.map_or(usize::MAX, |map| map.piece_count().div_ceil(4).max(2));
    let mut corrupt = None;
    let mut received = 0_u64;

    let result = perform(request, mirror, None, &mut |offset, bytes| {
        store.write_payload(file, offset, bytes, faults)?;
        received = offset + bytes.len() as u64;
        if let Some(verifier) = verifier.as_mut() {
            verifier.update(bytes);
            if verifier.failed_so_far().len() >= abort_after {
                corrupt = Some(format!(
                    "{} of {} pieces already failed their trusted hash",
                    verifier.failed_so_far().len(),
                    map.map_or(0, PieceMap::piece_count)
                ));
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "abandoning a mirror that is failing trusted piece hashes",
                ));
            }
        }
        Ok(())
    });
    match result {
        Ok(()) => Ok(received),
        Err(failure) => Err(match (corrupt, failure) {
            (Some(detail), _) => MirrorFailure::Corrupt(detail),
            (None, failure) => failure,
        }),
    }
}

fn fetch_range(
    request: &VerifiedDownloadRequest,
    store: &CheckpointStore,
    file: &mut File,
    mirror: &Mirror,
    start: u64,
    length: u64,
    faults: &dyn FaultInjector,
) -> Result<(), MirrorFailure> {
    perform(
        request,
        mirror,
        Some((start, length)),
        &mut |offset, bytes| store.write_payload(file, offset, bytes, faults),
    )
}

/// One bounded HTTP request against one mirror, gated by the process-wide
/// request budget and by a wall-clock ceiling.
fn perform(
    request: &VerifiedDownloadRequest,
    mirror: &Mirror,
    range: Option<(u64, u64)>,
    sink: &mut dyn FnMut(u64, &[u8]) -> io::Result<()>,
) -> Result<(), MirrorFailure> {
    perform_url(request, &mirror.url, range, true, sink)
}

fn perform_url(
    request: &VerifiedDownloadRequest,
    url: &str,
    range: Option<(u64, u64)>,
    update_received: bool,
    sink: &mut dyn FnMut(u64, &[u8]) -> io::Result<()>,
) -> Result<(), MirrorFailure> {
    use std::cell::{Cell, RefCell};

    let _permit = transfer::http_budget()
        .reserve(0, &|| request.cancellation.is_cancelled())
        .map_err(|error| match error {
            TransferError::Cancelled => MirrorFailure::Cancelled,
            other => MirrorFailure::Protocol(other.to_string()),
        })?;

    let context = HttpRequestContext {
        cookie_lines: request.context.cookie_lines.clone(),
        referer: request.context.referer.clone(),
        user_agent: request.context.user_agent.clone(),
        // Mirrors are other origins: request headers stay with the source.
        custom_headers: Vec::new(),
        proxy: request.context.proxy.clone(),
        http2_prior_knowledge: false,
        pacer: request.pacer.clone(),
        pool: (request.context.is_credential_free()
            && !request.context.has_proxy()
            && is_public_mirror_url(url))
        .then(|| request.pool.clone())
        .flatten(),
        ..HttpRequestContext::default()
    };
    let headers = RefCell::new(ResponseHeaders::default());
    let offset = Cell::new(range.map_or(0, |(start, _)| start));
    let body_bytes = Cell::new(0_u64);

    let transfer_result = fetch_single_request(
        url,
        &context,
        BUFFER_BYTES,
        range,
        request.mirror_attempt_timeout,
        |line| headers.borrow_mut().ingest(line),
        |data| {
            if body_bytes.get() == 0
                && let Err(reason) = check_headers(&headers.borrow(), range)
            {
                return Err(MirrorFailure::Protocol(reason));
            }
            if let Err(error) = sink(offset.get(), data) {
                return Err(MirrorFailure::Storage(error));
            }
            offset.set(offset.get() + data.len() as u64);
            body_bytes.set(body_bytes.get() + data.len() as u64);
            if update_received {
                request.cancellation.set_received(offset.get());
            }
            if let Some(pacer) = &request.pacer {
                pacer.consume(data.len(), &|| request.cancellation.is_cancelled());
            }
            Ok(())
        },
        || request.cancellation.is_cancelled(),
    );

    if let Err(error) = transfer_result {
        return Err(match error {
            SingleTransferError::Callback(failure) => failure,
            SingleTransferError::Cancelled => MirrorFailure::Cancelled,
            SingleTransferError::Offline(detail) => MirrorFailure::Offline(detail),
            SingleTransferError::TimedOut { detail, responded } => {
                let responded =
                    responded || headers.borrow().status.is_some() || body_bytes.get() > 0;
                if responded {
                    MirrorFailure::Slow(detail)
                } else {
                    MirrorFailure::Offline(detail)
                }
            }
            SingleTransferError::Protocol(detail) => MirrorFailure::Protocol(detail),
        });
    }

    let headers = headers.into_inner();
    if let Err(reason) = check_headers(&headers, range) {
        return Err(MirrorFailure::Protocol(reason));
    }
    let declared = expected_body_len(&headers, range);
    if let Some(expected) = declared
        && expected != body_bytes.get()
    {
        return Err(MirrorFailure::Protocol(format!(
            "mirror declared {expected} bytes and delivered {}",
            body_bytes.get()
        )));
    }
    if let Some((_, length)) = range
        && body_bytes.get() != length
    {
        return Err(MirrorFailure::Protocol(format!(
            "mirror delivered {} bytes for a {length} byte range",
            body_bytes.get()
        )));
    }
    Ok(())
}

fn check_headers(headers: &ResponseHeaders, range: Option<(u64, u64)>) -> Result<(), String> {
    match range {
        None => {
            if headers.status == Some(200) {
                Ok(())
            } else {
                Err(format!(
                    "HTTP status {}",
                    headers.status.unwrap_or_default()
                ))
            }
        }
        Some((start, length)) => {
            if headers.status != Some(206) {
                return Err(format!(
                    "a byte range needs 206, got {}",
                    headers.status.unwrap_or_default()
                ));
            }
            match headers.content_range {
                Some(content_range)
                    if content_range.start == start && content_range.end == start + length - 1 =>
                {
                    Ok(())
                }
                _ => Err("the mirror answered a different byte range".to_owned()),
            }
        }
    }
}

fn expected_body_len(headers: &ResponseHeaders, range: Option<(u64, u64)>) -> Option<u64> {
    if range.is_some() {
        headers
            .content_range
            .map(|content_range| content_range.end - content_range.start + 1)
    } else {
        headers.content_length
    }
}

// ---------------------------------------------------------------------------
// Publication and error mapping
// ---------------------------------------------------------------------------

fn publish(
    request: &VerifiedDownloadRequest,
    store: &CheckpointStore,
    url: &str,
    key: String,
    total: u64,
    observed: String,
    faults: &dyn FaultInjector,
) -> Result<crate::DownloadedFile, VerifiedDownloadError> {
    let mut intent = CheckpointRecord::downloading(key, total, observed, None, Some(total));
    intent.phase = CheckpointPhase::PublicationIntent;
    let intent = store
        .commit(intent, faults)
        .map_err(|error| storage(store, error))?;
    let download_request = as_download_request(request, url);
    transfer::publish(&download_request, store, &intent, faults).map_err(from_download_error)
}

fn as_download_request(request: &VerifiedDownloadRequest, url: &str) -> DownloadRequest {
    DownloadRequest {
        url: url.to_owned(),
        destination: request.destination.clone(),
        cancellation: request.cancellation.clone(),
        cancel_cleanup: request.cancel_cleanup,
        context: request.context.clone(),
        // This path verifies against its own trusted digests and piece hashes.
        expected_sha256: None,
        max_connections: None,
        pacer: None,
        pool: None,
    }
}

fn from_download_error(error: DownloadError) -> VerifiedDownloadError {
    match error {
        DownloadError::InvalidUrl => VerifiedDownloadError::NoUsableMirror,
        DownloadError::InvalidDestination(path) => VerifiedDownloadError::InvalidDestination(path),
        DownloadError::DestinationExists {
            destination,
            staging,
        } => VerifiedDownloadError::DestinationExists {
            destination,
            staging,
        },
        DownloadError::Cancelled { staging } => VerifiedDownloadError::Cancelled { staging },
        DownloadError::Transport { detail, staging } => VerifiedDownloadError::MirrorsExhausted {
            detail,
            mirrors: Vec::new(),
            staging,
        },
        DownloadError::Storage {
            path,
            detail,
            staging,
        } => VerifiedDownloadError::Storage {
            path,
            detail,
            staging,
        },
        // Not produced here: this path never sets `expected_sha256` and checks
        // its own trusted digests instead. Mapped to a failure, not a panic.
        mismatch @ DownloadError::ChecksumMismatch { .. } => {
            VerifiedDownloadError::MirrorsExhausted {
                detail: mismatch.to_string(),
                mirrors: Vec::new(),
                staging: None,
            }
        }
        rejected @ DownloadError::SecurityRejected { .. } => {
            let staging = match &rejected {
                DownloadError::SecurityRejected { staging, .. } => staging.clone(),
                _ => None,
            };
            VerifiedDownloadError::MirrorsExhausted {
                detail: rejected.to_string(),
                mirrors: Vec::new(),
                staging,
            }
        }
    }
}

fn cancelled(request: &VerifiedDownloadRequest, store: &CheckpointStore) -> VerifiedDownloadError {
    let download_request = as_download_request(request, "");
    from_download_error(transfer::cancelled(&download_request, store))
}

fn storage(store: &CheckpointStore, error: io::Error) -> VerifiedDownloadError {
    from_download_error(transfer::storage_detail(store, error))
}

#[cfg(test)]
mod tests {
    use super::*;
    use fetchpath_metalink::ParseLimits;
    use std::fs;
    use std::io::Write;
    use std::net::{TcpListener, TcpStream};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::thread::{self, JoinHandle};
    use std::time::{Instant, SystemTime, UNIX_EPOCH};

    const PIECE_LENGTH: u64 = 1024;

    fn temp_dir(label: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "fetchpath-metalink-{label}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&path).unwrap();
        path
    }

    fn payload() -> Vec<u8> {
        (0..2500_u32).map(|index| (index % 251) as u8).collect()
    }

    fn hex(bytes: &[u8]) -> String {
        format!("{:x}", Sha256::digest(bytes))
    }

    fn piece_map(body: &[u8]) -> PieceMap {
        let hashes = body
            .chunks(PIECE_LENGTH as usize)
            .map(|chunk| -> [u8; 32] { Sha256::digest(chunk).into() })
            .collect();
        PieceMap::new(
            PIECE_LENGTH,
            body.len() as u64,
            hashes,
            &ParseLimits::default(),
        )
        .unwrap()
    }

    /// Damages one byte inside one piece, leaving every other piece intact.
    fn damage(body: &[u8], piece: usize, seed: u8) -> Vec<u8> {
        let mut damaged = body.to_vec();
        let offset = piece * PIECE_LENGTH as usize + 7;
        damaged[offset] ^= seed;
        damaged
    }

    struct MirrorServer {
        url: String,
        stop: Arc<AtomicBool>,
        worker: Option<JoinHandle<()>>,
    }

    impl Drop for MirrorServer {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Release);
            if let Some(worker) = self.worker.take() {
                let _ = worker.join();
            }
        }
    }

    /// A loopback mirror that answers 200 and 206 and can be made slow.
    fn mirror(body: Vec<u8>, chunk: usize, delay: Option<Duration>) -> MirrorServer {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let url = format!("http://{}/payload.bin", listener.local_addr().unwrap());
        let stop = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&stop);
        let worker = thread::spawn(move || {
            while !flag.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((stream, _)) => serve(stream, &body, chunk, delay),
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        MirrorServer {
            url,
            stop,
            worker: Some(worker),
        }
    }

    /// A URL nothing is listening on, so a connection is refused outright.
    fn offline_url() -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        drop(listener);
        format!("http://{address}/payload.bin")
    }

    fn serve(mut stream: TcpStream, body: &[u8], chunk: usize, delay: Option<Duration>) {
        stream.set_nonblocking(false).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut request = Vec::new();
        let mut buffer = [0_u8; 1024];
        while !request.windows(4).any(|window| window == b"\r\n\r\n") {
            match stream.read(&mut buffer) {
                Ok(0) | Err(_) => return,
                Ok(read) => request.extend_from_slice(&buffer[..read]),
            }
        }
        let request = String::from_utf8_lossy(&request).into_owned();
        let range = request.lines().find_map(|line| {
            let (name, value) = line.split_once(':')?;
            if !name.eq_ignore_ascii_case("range") {
                return None;
            }
            let (start, end) = value.trim().strip_prefix("bytes=")?.split_once('-')?;
            Some((start.parse::<usize>().ok()?, end.parse::<usize>().ok()?))
        });
        let (status, selected, content_range) = match range {
            Some((start, end)) if end < body.len() && start <= end => (
                206,
                &body[start..=end],
                Some(format!("bytes {start}-{end}/{}", body.len())),
            ),
            Some(_) => (416, &body[..0], None),
            None => (200, body, None),
        };
        let mut headers = format!(
            "HTTP/1.1 {status} Test\r\nAccept-Ranges: bytes\r\nContent-Length: {}\r\nConnection: close\r\n",
            selected.len()
        );
        if let Some(content_range) = content_range {
            headers.push_str(&format!("Content-Range: {content_range}\r\n"));
        }
        headers.push_str("\r\n");
        if stream.write_all(headers.as_bytes()).is_err() {
            return;
        }
        for piece in selected.chunks(chunk.max(1)) {
            if let Some(delay) = delay {
                thread::sleep(delay);
            }
            if stream.write_all(piece).is_err() {
                return;
            }
            let _ = stream.flush();
        }
    }

    fn request(
        mirrors: Vec<MirrorSource>,
        destination: PathBuf,
        timeout: Duration,
    ) -> VerifiedDownloadRequest {
        VerifiedDownloadRequest {
            mirror_attempt_timeout: timeout,
            ..VerifiedDownloadRequest::new(mirrors, destination)
        }
    }

    #[test]
    fn trusted_piece_hashes_repair_exactly_the_damaged_piece_from_another_mirror() {
        let dir = temp_dir("selective-repair");
        let destination = dir.join("payload.bin");
        let body = payload();
        let bad = mirror(damage(&body, 1, 0xff), 4096, None);
        let good = mirror(body.clone(), 4096, None);

        let done = download_verified(VerifiedDownloadRequest {
            expected_bytes: Some(body.len() as u64),
            expected_sha256: Some(hex(&body)),
            pieces: Some(piece_map(&body)),
            ..request(
                vec![
                    MirrorSource::with_priority(bad.url.clone(), 1),
                    MirrorSource::with_priority(good.url.clone(), 2),
                ],
                destination.clone(),
                Duration::from_secs(10),
            )
        })
        .unwrap();

        assert_eq!(done.verification, VerificationLevel::PieceHashes);
        assert_eq!(done.repaired_pieces, vec![1]);
        assert_eq!(done.conservative_restarts, 0);
        assert_eq!(done.bytes, body.len() as u64);
        assert_eq!(done.observed_sha256, hex(&body));
        assert_eq!(fs::read(&destination).unwrap(), body);
        assert_eq!(done.mirrors[0].outcome, MirrorOutcome::Corrupt);
        assert_eq!(done.mirrors[0].corrupt_observations, 1);
        assert!(done.mirrors[0].deprioritised);
        assert_eq!(done.mirrors[1].outcome, MirrorOutcome::Repaired);
        assert_eq!(done.mirrors[1].bytes_delivered, PIECE_LENGTH);
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn an_offline_mirror_fails_over_to_a_healthy_one() {
        let dir = temp_dir("offline-failover");
        let destination = dir.join("payload.bin");
        let body = payload();
        let good = mirror(body.clone(), 4096, None);

        let done = download_verified(VerifiedDownloadRequest {
            expected_bytes: Some(body.len() as u64),
            expected_sha256: Some(hex(&body)),
            pieces: Some(piece_map(&body)),
            ..request(
                vec![
                    MirrorSource::with_priority(offline_url(), 1),
                    MirrorSource::with_priority(good.url.clone(), 2),
                ],
                destination.clone(),
                Duration::from_secs(10),
            )
        })
        .unwrap();

        assert_eq!(done.verification, VerificationLevel::PieceHashes);
        assert!(done.repaired_pieces.is_empty());
        assert_eq!(fs::read(&destination).unwrap(), body);
        assert_eq!(done.mirrors[0].outcome, MirrorOutcome::Offline);
        assert_eq!(done.mirrors[0].offline_observations, 1);
        assert_eq!(done.mirrors[0].bytes_delivered, 0);
        assert!(done.mirrors[0].deprioritised);
        assert_eq!(done.mirrors[1].outcome, MirrorOutcome::Delivered);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_slow_mirror_is_deprioritised_without_hanging_the_transfer() {
        let dir = temp_dir("slow-deprioritised");
        let destination = dir.join("payload.bin");
        let body = payload();
        // The limit must outlast a busy host delaying the first response: no
        // response at all within it counts as offline, not slow.
        let slow = mirror(body.clone(), 128, Some(Duration::from_secs(1)));
        let good = mirror(body.clone(), 4096, None);

        let started = Instant::now();
        let done = download_verified(VerifiedDownloadRequest {
            expected_bytes: Some(body.len() as u64),
            expected_sha256: Some(hex(&body)),
            pieces: Some(piece_map(&body)),
            ..request(
                vec![
                    MirrorSource::with_priority(slow.url.clone(), 1),
                    MirrorSource::with_priority(good.url.clone(), 2),
                ],
                destination.clone(),
                Duration::from_secs(2),
            )
        })
        .unwrap();
        let elapsed = started.elapsed();

        assert_eq!(done.verification, VerificationLevel::PieceHashes);
        assert_eq!(fs::read(&destination).unwrap(), body);
        assert_eq!(done.mirrors[0].outcome, MirrorOutcome::Slow);
        assert_eq!(done.mirrors[0].slow_observations, 1);
        assert!(done.mirrors[0].deprioritised);
        assert_eq!(done.mirrors[1].outcome, MirrorOutcome::Delivered);
        assert!(
            elapsed < Duration::from_secs(10),
            "the slow mirror stalled the transfer for {elapsed:?}"
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_final_hash_only_mismatch_restarts_conservatively_and_claims_no_repair() {
        let dir = temp_dir("final-hash-only");
        let destination = dir.join("payload.bin");
        let body = payload();
        let bad = mirror(damage(&body, 1, 0x5a), 4096, None);
        let good = mirror(body.clone(), 4096, None);

        let done = download_verified(VerifiedDownloadRequest {
            expected_bytes: Some(body.len() as u64),
            expected_sha256: Some(hex(&body)),
            pieces: None,
            ..request(
                vec![
                    MirrorSource::with_priority(bad.url.clone(), 1),
                    MirrorSource::with_priority(good.url.clone(), 2),
                ],
                destination.clone(),
                Duration::from_secs(10),
            )
        })
        .unwrap();

        assert_eq!(done.verification, VerificationLevel::FinalHashOnly);
        // No piece map means no fault localization, so no repair may be claimed.
        assert!(done.repaired_pieces.is_empty());
        assert_eq!(done.conservative_restarts, 1);
        assert_eq!(fs::read(&destination).unwrap(), body);
        assert_eq!(done.mirrors[0].outcome, MirrorOutcome::Corrupt);
        assert_eq!(done.mirrors[0].corrupt_observations, 1);
        assert_eq!(done.mirrors[1].outcome, MirrorOutcome::Delivered);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn nothing_is_published_when_every_mirror_fails_verification() {
        let dir = temp_dir("all-corrupt");
        let destination = dir.join("payload.bin");
        let body = payload();
        let first = mirror(damage(&body, 1, 0xff), 4096, None);
        let second = mirror(damage(&body, 1, 0x0f), 4096, None);

        let error = download_verified(VerifiedDownloadRequest {
            expected_bytes: Some(body.len() as u64),
            expected_sha256: Some(hex(&body)),
            pieces: Some(piece_map(&body)),
            ..request(
                vec![
                    MirrorSource::with_priority(first.url.clone(), 1),
                    MirrorSource::with_priority(second.url.clone(), 2),
                ],
                destination.clone(),
                Duration::from_secs(10),
            )
        })
        .unwrap_err();

        assert!(
            matches!(error, VerifiedDownloadError::VerificationFailed { .. }),
            "expected a verification failure, got {error:?}"
        );
        assert!(!destination.exists());
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 0);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_whole_file_hash_mismatch_is_refused_even_when_every_piece_matches() {
        let dir = temp_dir("piece-vs-final");
        let destination = dir.join("payload.bin");
        let body = payload();
        let only = mirror(body.clone(), 4096, None);

        let error = download_verified(VerifiedDownloadRequest {
            expected_bytes: Some(body.len() as u64),
            expected_sha256: Some(hex(b"a different representation")),
            pieces: Some(piece_map(&body)),
            ..request(
                vec![MirrorSource::with_priority(only.url.clone(), 1)],
                destination.clone(),
                Duration::from_secs(10),
            )
        })
        .unwrap_err();

        assert!(matches!(
            error,
            VerifiedDownloadError::VerificationFailed { .. }
        ));
        assert!(!destination.exists());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn bytes_without_a_trusted_digest_are_reported_as_unverified() {
        let dir = temp_dir("unverified");
        let destination = dir.join("payload.bin");
        let body = payload();
        let only = mirror(body.clone(), 4096, None);

        let done = download_verified(request(
            vec![MirrorSource::new(format!(
                "{}?token=private-signed-value",
                only.url
            ))],
            destination.clone(),
            Duration::from_secs(10),
        ))
        .unwrap();

        assert_eq!(done.verification, VerificationLevel::Unverified);
        assert!(done.repaired_pieces.is_empty());
        assert_eq!(done.observed_sha256, hex(&body));
        assert_eq!(fs::read(&destination).unwrap(), body);
        // A signed mirror URL never reaches a report.
        assert!(
            !done.mirrors[0]
                .redacted_url
                .contains("private-signed-value")
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn every_mirror_offline_reports_exhaustion_and_publishes_nothing() {
        let dir = temp_dir("all-offline");
        let destination = dir.join("payload.bin");
        let error = download_verified(request(
            vec![
                MirrorSource::with_priority(offline_url(), 1),
                MirrorSource::with_priority(offline_url(), 2),
            ],
            destination.clone(),
            Duration::from_secs(5),
        ))
        .unwrap_err();

        assert!(
            matches!(error, VerifiedDownloadError::MirrorsExhausted { .. }),
            "expected exhaustion, got {error:?}"
        );
        assert!(!destination.exists());
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 0);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_non_http_mirror_list_is_refused_before_anything_is_created() {
        let dir = temp_dir("unsupported");
        let destination = dir.join("payload.bin");
        assert!(matches!(
            download_verified(request(
                vec![MirrorSource::new("ftp://example.test/payload.bin")],
                destination.clone(),
                Duration::from_secs(5),
            )),
            Err(VerifiedDownloadError::NoUsableMirror)
        ));
        assert!(!destination.exists());
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 0);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn an_existing_destination_is_never_replaced() {
        let dir = temp_dir("destination-conflict");
        let destination = dir.join("payload.bin");
        fs::write(&destination, b"keep me").unwrap();
        assert!(matches!(
            download_verified(request(
                vec![MirrorSource::new("http://127.0.0.1:9/payload.bin")],
                destination.clone(),
                Duration::from_secs(5),
            )),
            Err(VerifiedDownloadError::DestinationExists { .. })
        ));
        assert_eq!(fs::read(&destination).unwrap(), b"keep me");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_mirror_delivered_download_reports_a_network_source() {
        let dir = temp_dir("delivery-source");
        let body = payload();
        let server = mirror(body.clone(), 4096, None);
        let destination = dir.join("payload.bin");

        let done = download_verified(VerifiedDownloadRequest {
            expected_bytes: Some(body.len() as u64),
            expected_sha256: Some(hex(&body)),
            ..request(
                vec![MirrorSource::new(server.url.clone())],
                destination,
                Duration::from_secs(5),
            )
        })
        .expect("download succeeds");

        assert_eq!(done.source, DeliverySource::Network);
        assert_eq!(done.verification, VerificationLevel::FinalHashOnly);
        fs::remove_dir_all(dir).unwrap();
    }

    fn open_cache(dir: &Path) -> fetchpath_cache::ContentCache {
        fetchpath_cache::ContentCache::open(
            &dir.join("cache"),
            fetchpath_cache::CacheConfig::new(1 << 20, 1 << 20),
        )
        .expect("cache opens")
    }

    #[test]
    fn a_populated_cache_completes_the_download_with_every_mirror_unreachable() {
        let dir = temp_dir("offline-reuse");
        let body = payload();
        let digest = hex(&body);

        // Seed the cache from a file that is not the destination.
        let seed = dir.join("seed.bin");
        fs::write(&seed, &body).unwrap();
        let mut cache = open_cache(&dir);
        let id = fetchpath_cache::ContentId::from_expected_sha256(&digest).expect("valid digest");
        cache
            .insert(
                &id,
                &seed,
                fetchpath_cache::CachedVerification::FinalHashOnly,
                fetchpath_cache::Provenance::Public,
            )
            .expect("seeded");

        let destination = dir.join("payload.bin");
        let done = download_verified_cached(
            VerifiedDownloadRequest {
                expected_bytes: Some(body.len() as u64),
                expected_sha256: Some(digest.clone()),
                ..request(
                    vec![MirrorSource::new(offline_url())],
                    destination.clone(),
                    Duration::from_secs(5),
                )
            },
            &mut cache,
        )
        .expect("completes from cache");

        assert_eq!(done.source, DeliverySource::LocalCache);
        assert_eq!(done.verification, VerificationLevel::FinalHashOnly);
        assert_eq!(done.observed_sha256, digest);
        assert_eq!(fs::read(&destination).unwrap(), body);
        assert!(
            done.mirrors.iter().all(|report| report.attempts == 0),
            "no mirror was contacted"
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_verified_network_download_populates_the_cache_for_next_time() {
        let dir = temp_dir("cache-populate");
        let body = payload();
        let digest = hex(&body);
        let server = mirror(body.clone(), 4096, None);
        let mut cache = open_cache(&dir);

        let done = download_verified_cached(
            VerifiedDownloadRequest {
                expected_bytes: Some(body.len() as u64),
                expected_sha256: Some(digest.clone()),
                ..request(
                    vec![MirrorSource::new(server.url.clone())],
                    dir.join("payload.bin"),
                    Duration::from_secs(5),
                )
            },
            &mut cache,
        )
        .expect("downloads");
        assert_eq!(done.source, DeliverySource::Network);

        let id = fetchpath_cache::ContentId::from_expected_sha256(&digest).expect("valid");
        let entry = cache
            .lookup(&id)
            .expect("cached after a verified completion");
        assert_eq!(entry.bytes, body.len() as u64);
        assert_eq!(entry.provenance, fetchpath_cache::Provenance::Public);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_download_carrying_credentials_is_cached_as_credentialed() {
        let dir = temp_dir("cache-credentialed");
        let body = payload();
        let digest = hex(&body);
        let server = mirror(body.clone(), 4096, None);
        let mut cache = open_cache(&dir);

        download_verified_cached(
            VerifiedDownloadRequest {
                expected_bytes: Some(body.len() as u64),
                expected_sha256: Some(digest.clone()),
                context: RequestContext::new(vec!["session=secret".to_owned()], None)
                    .expect("valid context"),
                ..request(
                    vec![MirrorSource::new(server.url.clone())],
                    dir.join("payload.bin"),
                    Duration::from_secs(5),
                )
            },
            &mut cache,
        )
        .expect("downloads");

        let id = fetchpath_cache::ContentId::from_expected_sha256(&digest).expect("valid");
        let entry = cache.lookup(&id).expect("cached");
        assert_eq!(entry.provenance, fetchpath_cache::Provenance::Credentialed);
        assert!(
            !entry.is_shareable(),
            "credentialed bytes never become shareable"
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_download_from_a_signed_url_is_cached_as_credentialed() {
        let dir = temp_dir("cache-signed-url");
        let body = payload();
        let digest = hex(&body);
        let server = mirror(body.clone(), 4096, None);
        let mut cache = open_cache(&dir);

        // No cookies, but the mirror URL carries a query string. The report's
        // redacted URL cannot show this, so provenance must be read from the
        // original source list instead.
        let signed = format!("{}?token=secret", server.url);
        download_verified_cached(
            VerifiedDownloadRequest {
                expected_bytes: Some(body.len() as u64),
                expected_sha256: Some(digest.clone()),
                ..request(
                    vec![MirrorSource::new(signed)],
                    dir.join("payload.bin"),
                    Duration::from_secs(5),
                )
            },
            &mut cache,
        )
        .expect("downloads");

        let id = fetchpath_cache::ContentId::from_expected_sha256(&digest).expect("valid");
        let entry = cache.lookup(&id).expect("cached");
        assert_eq!(entry.provenance, fetchpath_cache::Provenance::Credentialed);
        assert!(!entry.is_shareable());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn an_unverified_download_is_never_cached() {
        let dir = temp_dir("cache-unverified");
        let body = payload();
        let server = mirror(body.clone(), 4096, None);
        let mut cache = open_cache(&dir);

        // No expected digest and no piece map: nothing trusted to key on.
        let done = download_verified_cached(
            request(
                vec![MirrorSource::new(server.url.clone())],
                dir.join("payload.bin"),
                Duration::from_secs(5),
            ),
            &mut cache,
        )
        .expect("downloads");

        assert_eq!(done.verification, VerificationLevel::Unverified);
        assert_eq!(done.source, DeliverySource::Network);
        assert_eq!(
            cache.entries().len(),
            0,
            "unverified bytes are not eligible"
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_tampered_cache_entry_falls_through_to_the_network_rather_than_failing() {
        let dir = temp_dir("cache-tampered-fallthrough");
        let body = payload();
        let digest = hex(&body);
        let server = mirror(body.clone(), 4096, None);

        let seed = dir.join("seed.bin");
        fs::write(&seed, &body).unwrap();
        let mut cache = open_cache(&dir);
        let id = fetchpath_cache::ContentId::from_expected_sha256(&digest).expect("valid");
        cache
            .insert(
                &id,
                &seed,
                fetchpath_cache::CachedVerification::FinalHashOnly,
                fetchpath_cache::Provenance::Public,
            )
            .expect("seeded");

        fs::write(cache.path_for(&id), b"not the promised bytes").unwrap();

        let destination = dir.join("payload.bin");
        let done = download_verified_cached(
            VerifiedDownloadRequest {
                expected_bytes: Some(body.len() as u64),
                expected_sha256: Some(digest.clone()),
                ..request(
                    vec![MirrorSource::new(server.url.clone())],
                    destination.clone(),
                    Duration::from_secs(5),
                )
            },
            &mut cache,
        )
        .expect("falls through and succeeds");

        assert_eq!(done.source, DeliverySource::Network);
        assert_eq!(fs::read(&destination).unwrap(), body);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_piece_identified_download_round_trips_through_the_cache() {
        let dir = temp_dir("cache-pieces");
        let body = payload();
        let map = piece_map(&body);

        let seed = dir.join("seed.bin");
        fs::write(&seed, &body).unwrap();
        let mut cache = open_cache(&dir);
        let id = fetchpath_cache::ContentId::from_piece_map(&map);
        cache
            .insert(
                &id,
                &seed,
                fetchpath_cache::CachedVerification::PieceHashes,
                fetchpath_cache::Provenance::Public,
            )
            .expect("seeded");

        let destination = dir.join("payload.bin");
        let done = download_verified_cached(
            VerifiedDownloadRequest {
                pieces: Some(map),
                ..request(
                    vec![MirrorSource::new(offline_url())],
                    destination.clone(),
                    Duration::from_secs(5),
                )
            },
            &mut cache,
        )
        .expect("completes from cache");

        assert_eq!(done.source, DeliverySource::LocalCache);
        assert_eq!(done.verification, VerificationLevel::PieceHashes);
        assert!(done.repaired_pieces.is_empty(), "nothing was repaired");
        assert_eq!(fs::read(&destination).unwrap(), body);
        fs::remove_dir_all(dir).unwrap();
    }

    /// A peer that writes fixed bytes, and counts how often it was asked.
    struct FakePeer {
        fingerprint: [u8; 32],
        bytes: Option<Vec<u8>>,
        asked: std::cell::Cell<u32>,
    }

    impl FakePeer {
        fn holding(tag: u8, bytes: &[u8]) -> Self {
            Self {
                fingerprint: [tag; 32],
                bytes: Some(bytes.to_vec()),
                asked: std::cell::Cell::new(0),
            }
        }

        fn empty(tag: u8) -> Self {
            Self {
                fingerprint: [tag; 32],
                bytes: None,
                asked: std::cell::Cell::new(0),
            }
        }
    }

    impl PeerSource for FakePeer {
        fn fingerprint(&self) -> [u8; 32] {
            self.fingerprint
        }

        fn fetch(&self, _id: &ContentId, ceiling: u64, into: &Path) -> io::Result<bool> {
            self.asked.set(self.asked.get() + 1);
            match &self.bytes {
                Some(bytes) if bytes.len() as u64 <= ceiling => {
                    fs::write(into, bytes)?;
                    Ok(true)
                }
                _ => Ok(false),
            }
        }
    }

    fn peer_request(body: &[u8], destination: PathBuf) -> VerifiedDownloadRequest {
        VerifiedDownloadRequest {
            expected_bytes: Some(body.len() as u64),
            expected_sha256: Some(hex(body)),
            ..request(
                vec![MirrorSource::new(offline_url())],
                destination,
                Duration::from_secs(5),
            )
        }
    }

    #[test]
    fn a_paired_peer_completes_the_download_after_verification_with_every_mirror_unreachable() {
        let dir = temp_dir("peer-delivers");
        let body = payload();
        let mut cache = open_cache(&dir);
        let destination = dir.join("payload.bin");
        let without = FakePeer::empty(1);
        let holder = FakePeer::holding(2, &body);

        let done = download_verified_shared(
            peer_request(&body, destination.clone()),
            &mut cache,
            &[&without, &holder],
        )
        .expect("completes from a peer");

        assert_eq!(
            done.source,
            DeliverySource::Peer {
                fingerprint: [2; 32]
            }
        );
        assert_eq!(done.verification, VerificationLevel::FinalHashOnly);
        assert_eq!(fs::read(&destination).unwrap(), body);
        assert_eq!(
            done.peers
                .iter()
                .map(|peer| peer.outcome)
                .collect::<Vec<_>>(),
            vec![PeerOutcome::Unavailable, PeerOutcome::Delivered]
        );
        assert!(done.mirrors.iter().all(|report| report.attempts == 0));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn bytes_from_a_peer_are_not_inserted_into_the_cache() {
        let dir = temp_dir("peer-not-cached");
        let body = payload();
        let mut cache = open_cache(&dir);
        let holder = FakePeer::holding(2, &body);
        download_verified_shared(
            peer_request(&body, dir.join("payload.bin")),
            &mut cache,
            &[&holder],
        )
        .expect("completes from a peer");
        // The receiver cannot verify the sender's provenance claim, so it must
        // not create an entry a later setting could share.
        assert!(cache.entries().is_empty());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn corrupt_peer_bytes_are_discarded_unpublished_and_that_peer_is_not_asked_again() {
        let dir = temp_dir("peer-corrupt");
        let body = payload();
        let mut tampered = body.clone();
        tampered[10] ^= 0xff;
        let mut cache = open_cache(&dir);
        let destination = dir.join("payload.bin");
        let liar = FakePeer::holding(3, &tampered);
        let honest = FakePeer::holding(4, &body);

        let done = download_verified_shared(
            peer_request(&body, destination.clone()),
            &mut cache,
            &[&liar, &honest],
        )
        .expect("the honest peer completes it");

        assert_eq!(
            done.source,
            DeliverySource::Peer {
                fingerprint: [4; 32]
            }
        );
        assert_eq!(done.peers[0].outcome, PeerOutcome::Corrupt);
        assert_eq!(liar.asked.get(), 1);
        assert_eq!(fs::read(&destination).unwrap(), body);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn when_every_peer_fails_the_mirrors_are_used_and_nothing_bad_is_published() {
        let dir = temp_dir("peer-fallthrough");
        let body = payload();
        let mut tampered = body.clone();
        tampered[0] ^= 1;
        let server = mirror(body.clone(), 4096, None);
        let mut cache = open_cache(&dir);
        let destination = dir.join("payload.bin");
        let liar = FakePeer::holding(5, &tampered);

        let done = download_verified_shared(
            VerifiedDownloadRequest {
                expected_bytes: Some(body.len() as u64),
                expected_sha256: Some(hex(&body)),
                ..request(
                    vec![MirrorSource::new(server.url.clone())],
                    destination.clone(),
                    Duration::from_secs(5),
                )
            },
            &mut cache,
            &[&liar],
        )
        .expect("the mirror completes it");

        assert_eq!(done.source, DeliverySource::Network);
        assert_eq!(done.peers[0].outcome, PeerOutcome::Corrupt);
        assert_eq!(fs::read(&destination).unwrap(), body);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_peer_is_never_asked_for_more_than_the_declared_size() {
        let dir = temp_dir("peer-ceiling");
        let body = payload();
        let mut padded = body.clone();
        padded.push(0);
        let mut cache = open_cache(&dir);
        // Holds one byte more than declared, so a correct ceiling refuses it.
        let bloated = FakePeer::holding(6, &padded);
        let result = download_verified_shared(
            peer_request(&body, dir.join("payload.bin")),
            &mut cache,
            &[&bloated],
        );
        assert!(result.is_err(), "the offline mirror is all that remains");
        assert!(!dir.join("payload.bin").exists());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_request_without_a_trusted_digest_never_asks_a_peer() {
        let dir = temp_dir("peer-untrusted");
        let body = payload();
        let mut cache = open_cache(&dir);
        let holder = FakePeer::holding(7, &body);
        let _ = download_verified_shared(
            request(
                vec![MirrorSource::new(offline_url())],
                dir.join("payload.bin"),
                Duration::from_secs(5),
            ),
            &mut cache,
            &[&holder],
        );
        assert_eq!(holder.asked.get(), 0);
        fs::remove_dir_all(dir).unwrap();
    }

    // -----------------------------------------------------------------------
    // FP-153: Concurrent multi-mirror striping & selective repair tests
    // -----------------------------------------------------------------------

    fn piece_map_sized(body: &[u8], piece_len: u64) -> PieceMap {
        let hashes = body
            .chunks(piece_len as usize)
            .map(|chunk| -> [u8; 32] { Sha256::digest(chunk).into() })
            .collect();
        PieceMap::new(
            piece_len,
            body.len() as u64,
            hashes,
            &ParseLimits::default(),
        )
        .unwrap()
    }

    /// A concurrent loopback mirror (spawns a thread per accepted connection)
    /// that can shape per-chunk delivery and record total served requests.
    fn concurrent_mirror(
        body: Vec<u8>,
        chunk: usize,
        delay: Option<Duration>,
    ) -> (MirrorServer, Arc<AtomicU64>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let url = format!("http://{}/payload.bin", listener.local_addr().unwrap());
        let stop = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&stop);
        let req_count = Arc::new(AtomicU64::new(0));
        let req_count_w = Arc::clone(&req_count);
        let worker = thread::spawn(move || {
            let mut conns = Vec::new();
            while !flag.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        req_count_w.fetch_add(1, Ordering::Relaxed);
                        let body = body.clone();
                        conns.push(thread::spawn(move || serve(stream, &body, chunk, delay)));
                    }
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
            for handle in conns {
                let _ = handle.join();
            }
        });
        (
            MirrorServer {
                url,
                stop,
                worker: Some(worker),
            },
            req_count,
        )
    }

    #[test]
    fn concurrent_multi_mirror_striping_distributes_pieces_and_beats_single_mirror() {
        let dir = temp_dir("stripe-speed");
        let piece_len = 32 * 1024_u64;
        let body: Vec<u8> = (0..(8 * piece_len as usize))
            .map(|i| ((i * 17) ^ (i >> 4)) as u8)
            .collect();
        let map = piece_map_sized(&body, piece_len);

        // Three shaped mirrors: each takes ~120 ms per 32 KiB piece.
        // Single-mirror sequential would take ~960 ms; 3-way striping takes ~360-480 ms.
        let (m1, c1) = concurrent_mirror(body.clone(), 8 * 1024, Some(Duration::from_millis(30)));
        let (m2, c2) = concurrent_mirror(body.clone(), 8 * 1024, Some(Duration::from_millis(30)));
        let (m3, c3) = concurrent_mirror(body.clone(), 8 * 1024, Some(Duration::from_millis(30)));

        let single_start = Instant::now();
        let single_dest = dir.join("single.bin");
        let single = download_verified(VerifiedDownloadRequest {
            expected_bytes: Some(body.len() as u64),
            expected_sha256: Some(hex(&body)),
            pieces: Some(map.clone()),
            max_concurrent_mirrors: 1,
            ..request(
                vec![MirrorSource::with_priority(m1.url.clone(), 1)],
                single_dest.clone(),
                Duration::from_secs(10),
            )
        })
        .unwrap();
        let single_elapsed = single_start.elapsed();
        assert_eq!(fs::read(&single_dest).unwrap(), body);
        assert_eq!(single.bytes, body.len() as u64);

        c1.store(0, Ordering::Relaxed);
        let striped_start = Instant::now();
        let striped_dest = dir.join("striped.bin");
        let striped = download_verified(VerifiedDownloadRequest {
            expected_bytes: Some(body.len() as u64),
            expected_sha256: Some(hex(&body)),
            pieces: Some(map),
            max_concurrent_mirrors: 3,
            ..request(
                vec![
                    MirrorSource::with_priority(m1.url.clone(), 1),
                    MirrorSource::with_priority(m2.url.clone(), 1),
                    MirrorSource::with_priority(m3.url.clone(), 1),
                ],
                striped_dest.clone(),
                Duration::from_secs(10),
            )
        })
        .unwrap();
        let striped_elapsed = striped_start.elapsed();

        assert_eq!(striped.verification, VerificationLevel::PieceHashes);
        assert!(striped.repaired_pieces.is_empty());
        assert_eq!(fs::read(&striped_dest).unwrap(), body);
        assert!(
            c1.load(Ordering::Relaxed) > 0
                && c2.load(Ordering::Relaxed) > 0
                && c3.load(Ordering::Relaxed) > 0,
            "all three healthy mirrors should share the striped extents ({}, {}, {})",
            c1.load(Ordering::Relaxed),
            c2.load(Ordering::Relaxed),
            c3.load(Ordering::Relaxed)
        );
        assert!(
            striped_elapsed < single_elapsed,
            "3-way striping ({striped_elapsed:?}) should beat single mirror ({single_elapsed:?})"
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn concurrent_striping_localizes_and_repairs_corrupt_pieces_and_skips_offline_mirrors() {
        let dir = temp_dir("stripe-corrupt-offline");
        let piece_len = 32 * 1024_u64;
        let body: Vec<u8> = (0..(6 * piece_len as usize))
            .map(|i| ((i * 29) ^ (i >> 3)) as u8)
            .collect();
        let map = piece_map_sized(&body, piece_len);

        // Corrupt every piece on m_bad so whichever piece it grabs during
        // striping is guaranteed to fail its trusted PieceMap hash.
        let mut bad_body = body.clone();
        for p in 0..6 {
            bad_body[p * piece_len as usize + 5] ^= 0xff;
        }
        let (m_bad, _) = concurrent_mirror(bad_body, 16 * 1024, None);
        let (m_good1, _) = concurrent_mirror(body.clone(), 16 * 1024, None);
        let (m_good2, _) = concurrent_mirror(body.clone(), 16 * 1024, None);

        let destination = dir.join("repaired.bin");
        let done = download_verified(VerifiedDownloadRequest {
            expected_bytes: Some(body.len() as u64),
            expected_sha256: Some(hex(&body)),
            pieces: Some(map),
            max_concurrent_mirrors: 4,
            ..request(
                vec![
                    MirrorSource::with_priority(offline_url(), 1),
                    MirrorSource::with_priority(m_bad.url.clone(), 1),
                    MirrorSource::with_priority(m_good1.url.clone(), 2),
                    MirrorSource::with_priority(m_good2.url.clone(), 2),
                ],
                destination.clone(),
                Duration::from_secs(10),
            )
        })
        .unwrap();

        assert_eq!(done.verification, VerificationLevel::PieceHashes);
        assert_eq!(done.conservative_restarts, 0);
        assert_eq!(fs::read(&destination).unwrap(), body);
        assert_eq!(done.mirrors[0].outcome, MirrorOutcome::Offline);
        assert_eq!(done.mirrors[1].outcome, MirrorOutcome::Corrupt);
        assert!(done.mirrors[1].corrupt_observations >= 1);
        assert!(
            !done.repaired_pieces.is_empty(),
            "corrupt mirror's failed piece(s) must be selectively repaired"
        );
        assert!(
            done.mirrors[2..=3]
                .iter()
                .any(|m| m.outcome == MirrorOutcome::Repaired),
            "at least one healthy mirror must be recorded as Repaired: {:?}",
            done.mirrors
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn concurrent_final_hash_only_striping_restarts_conservatively_on_corrupt_mirror() {
        let dir = temp_dir("stripe-final-hash");
        let body: Vec<u8> = (0..(256 * 1024))
            .map(|i| ((i * 13) ^ (i >> 2)) as u8)
            .collect();
        let mut bad_body = body.clone();
        for offset in (0..bad_body.len()).step_by(32 * 1024) {
            bad_body[offset] ^= 0xaa;
        }
        let (m_bad, _) = concurrent_mirror(bad_body, 16 * 1024, None);
        let (m_good, _) = concurrent_mirror(body.clone(), 16 * 1024, None);

        let destination = dir.join("final-only.bin");
        let done = download_verified(VerifiedDownloadRequest {
            expected_bytes: Some(body.len() as u64),
            expected_sha256: Some(hex(&body)),
            pieces: None,
            max_concurrent_mirrors: 2,
            ..request(
                vec![
                    MirrorSource::with_priority(m_bad.url.clone(), 1),
                    MirrorSource::with_priority(m_good.url.clone(), 2),
                ],
                destination.clone(),
                Duration::from_secs(10),
            )
        })
        .unwrap();

        assert_eq!(done.verification, VerificationLevel::FinalHashOnly);
        assert!(
            done.repaired_pieces.is_empty(),
            "FinalHashOnly must never claim piece repair"
        );
        assert!(
            done.conservative_restarts >= 1,
            "corrupt mirror without PieceMap must trigger conservative whole-file restart"
        );
        assert_eq!(fs::read(&destination).unwrap(), body);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn multi_mirror_signed_contributor_marks_cache_entry_credentialed() {
        let dir = temp_dir("stripe-signed-provenance");
        let piece_len = 32 * 1024_u64;
        let body: Vec<u8> = (0..(4 * piece_len as usize))
            .map(|i| (i % 251) as u8)
            .collect();
        let map = piece_map_sized(&body, piece_len);
        let (m_pub, _) = concurrent_mirror(body.clone(), 16 * 1024, None);
        let (m_signed, _) = concurrent_mirror(body.clone(), 16 * 1024, None);
        let mut cache = open_cache(&dir);

        let done = download_verified_cached(
            VerifiedDownloadRequest {
                expected_bytes: Some(body.len() as u64),
                expected_sha256: Some(hex(&body)),
                pieces: Some(map.clone()),
                max_concurrent_mirrors: 2,
                ..request(
                    vec![
                        MirrorSource::with_priority(m_pub.url.clone(), 1),
                        MirrorSource::with_priority(format!("{}?token=secret", m_signed.url), 1),
                    ],
                    dir.join("out.bin"),
                    Duration::from_secs(10),
                )
            },
            &mut cache,
        )
        .unwrap();

        assert_eq!(done.source, DeliverySource::Network);
        let id = fetchpath_cache::ContentId::from_piece_map(&map);
        let entry = cache.lookup(&id).expect("cached");
        if done.mirrors[1].bytes_delivered > 0 {
            assert_eq!(entry.provenance, fetchpath_cache::Provenance::Credentialed);
            assert!(!entry.is_shareable());
        }
        fs::remove_dir_all(dir).unwrap();
    }
}
