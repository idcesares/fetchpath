use crate::checkpoint::{
    COALESCE_FLUSH_BYTES, CommitQueue, CommitRequest, DEFAULT_WRITE_QUEUE_BUDGET, LaneCoalescer,
    PrefixTracker, ResponseHeaders, WriteQueue, source_key_with_context,
};
use crate::{CancelCleanup, DownloadError, DownloadRequest, DownloadedFile};
use fetchpath_http::{
    Chunk, CompatibilityContext, GlobalBudget, RequestContext as HttpRequestContext, ResumePoint,
    Scheduler, TransferError, TransferLimits, transfer_compatibility, transfer_resumable,
    validate_compatibility_request,
};
use fetchpath_storage::{
    CheckpointPhase, CheckpointRecord, CheckpointStore, CompletedExtent, FaultInjector, NoFaults,
    PublicationRecovery,
};
use sha2::{Digest, Sha256};
use std::cell::RefCell;
use std::fs::File;
use std::io;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

/// A checkpoint needs at least this many more contiguous bytes...
const CHECKPOINT_BYTES: u64 = 64 * 1024;
/// ...and at least this much time since the last one.
const CHECKPOINT_INTERVAL: Duration = Duration::from_secs(1);
/// Wake the background hasher whenever the contiguous prefix advances by this
/// much so SHA-256 stays pipelined concurrently with socket reads.
const HASH_PIPELINE_BYTES: u64 = 256 * 1024;
static HTTP_BUDGET: OnceLock<GlobalBudget> = OnceLock::new();

pub(crate) fn http_budget() -> &'static GlobalBudget {
    let limits = TransferLimits::default();
    // Unit tests run many downloads in one process. The real budget would
    // split its lanes among them and hide what each test is about.
    let requests = if cfg!(test) {
        limits.max_active_requests * 8
    } else {
        limits.max_active_requests
    };
    HTTP_BUDGET.get_or_init(|| {
        GlobalBudget::new(
            requests,
            limits.max_buffered_bytes * (requests / limits.max_active_requests),
        )
        .expect("default HTTP transfer budget must be valid")
    })
}

enum CallbackFailure {
    RestartRequired,
    Cancelled,
    /// The source answered in a way a second attempt will not change.
    Rejected(String),
    /// An explicit authentication, TLS trust, or SSH host-key refusal.
    SecurityRejected(&'static str, String),
    Transport(String),
    Storage(io::Error),
}

fn is_compatibility_url(url: &str) -> bool {
    url.starts_with("ftp://") || url.starts_with("ftps://") || url.starts_with("sftp://")
}

struct AttemptResult {
    headers: ResponseHeaders,
    final_len: u64,
    /// Single-pass SHA-256 over `[0, final_len)` verified by the pipelined
    /// hasher or validated from a complete retained checkpoint.
    digest: String,
}

pub(crate) fn download(request: DownloadRequest) -> Result<DownloadedFile, DownloadError> {
    download_with_faults(request, &NoFaults)
}

pub(crate) fn download_or_materialize(
    request: &DownloadRequest,
    materializer: Option<crate::FileMaterializer>,
    used_materializer: &mut bool,
) -> Result<DownloadedFile, DownloadError> {
    let Some(materialize) = materializer else {
        return download(request.clone());
    };
    let key = source_key_with_context(&request.url, &request.context.fingerprint());
    let Ok(store) = CheckpointStore::new(&request.destination, &key) else {
        return download(request.clone());
    };
    if request.destination.exists() || !matches!(store.latest(), Ok(None)) {
        return download(request.clone());
    }
    if request.cancellation.is_cancelled() {
        return Err(cancelled(request, &store));
    }
    // Without a checkpoint, a leftover file contains no trusted resume bytes.
    // Xet starts at the same staging path again, reusing verified cached chunks.
    match std::fs::remove_file(store.staging()) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(storage_detail(&store, error)),
    }
    let result = materialize(request, store.staging());
    if request.cancellation.is_cancelled() {
        return Err(cancelled(request, &store));
    }
    let Some((bytes, observed)) = result? else {
        return download(request.clone());
    };
    if let Some(expected) = mismatch(request, &observed) {
        let staging = store
            .remove_all()
            .err()
            .map(|_| store.staging().to_path_buf());
        return Err(DownloadError::ChecksumMismatch {
            expected,
            observed,
            published: None,
            staging,
        });
    }
    let mut intent = CheckpointRecord::downloading(key, bytes, observed, None, Some(bytes));
    intent.phase = CheckpointPhase::PublicationIntent;
    let intent = store
        .commit(intent, &NoFaults)
        .map_err(|error| storage_detail(&store, error))?;
    let done = publish_verified(request, &store, &intent, &NoFaults)?;
    *used_materializer = true;
    Ok(done)
}

pub fn download_with_faults(
    request: DownloadRequest,
    faults: &dyn FaultInjector,
) -> Result<DownloadedFile, DownloadError> {
    let is_compat = is_compatibility_url(&request.url);
    if !(request.url.starts_with("http://") || request.url.starts_with("https://") || is_compat) {
        return Err(DownloadError::InvalidUrl);
    }
    if is_compat {
        let default_ctx = CompatibilityContext::default();
        let compat_ctx = request.context.compatibility().unwrap_or(&default_ctx);
        if let Err(err) = validate_compatibility_request(&request.url, compat_ctx) {
            return Err(map_compat_validation_error(err));
        }
    }
    let context_fingerprint = request.context.fingerprint();
    let key = source_key_with_context(&request.url, &context_fingerprint);
    let store = CheckpointStore::new(&request.destination, &key).map_err(|error| {
        if error.kind() == io::ErrorKind::InvalidInput {
            DownloadError::InvalidDestination(request.destination.clone())
        } else {
            DownloadError::Storage {
                path: request.destination.clone(),
                detail: error.to_string(),
                staging: None,
            }
        }
    })?;
    let latest = store
        .latest()
        .map_err(|error| storage_error(&store, error))?;

    if let Some(record) = latest.as_ref()
        && record.phase == CheckpointPhase::PublicationIntent
    {
        match store
            .reconcile_publication(record)
            .map_err(|error| storage_error(&store, error))?
        {
            PublicationRecovery::Completed => {
                request.cancellation.mark_published();
                if let Some(expected) = mismatch(&request, &record.local_sha256) {
                    return Err(DownloadError::ChecksumMismatch {
                        expected,
                        observed: record.local_sha256.clone(),
                        published: Some(request.destination.clone()),
                        staging: None,
                    });
                }
                return Ok(completed(&request, record, None));
            }
            PublicationRecovery::Conflict => {
                return Err(DownloadError::DestinationExists {
                    destination: request.destination,
                    staging: Some(store.staging().to_path_buf()),
                });
            }
            PublicationRecovery::Pending => {
                if !store
                    .validate_staging(record)
                    .map_err(|error| storage_error(&store, error))?
                {
                    return Err(storage_detail(
                        &store,
                        io::Error::new(
                            io::ErrorKind::InvalidData,
                            "publication intent does not match retained staging bytes",
                        ),
                    ));
                }
                if let Some(expected) = mismatch(&request, &record.local_sha256) {
                    let staging = store
                        .remove_all()
                        .err()
                        .map(|_| store.staging().to_path_buf());
                    return Err(DownloadError::ChecksumMismatch {
                        expected,
                        observed: record.local_sha256.clone(),
                        published: None,
                        staging,
                    });
                }
                return publish(&request, &store, record, faults);
            }
            PublicationRecovery::NotPending => unreachable!(),
        }
    }

    if request.destination.exists() {
        return Err(DownloadError::DestinationExists {
            destination: request.destination,
            staging: latest.map(|_| store.staging().to_path_buf()),
        });
    }

    let mut recovered = recover_download(&store, latest.as_ref(), is_compat)?;
    let mut expected_total = latest
        .as_ref()
        .filter(|_| recovered.has_retained_bytes())
        .and_then(|record| record.expected_total);
    request
        .cancellation
        .set_received(recovered.retained_bytes());
    // A recovered checkpoint already carries the length the source stated on the
    // first attempt, so a resumed transfer shows its size before the first byte
    // of this attempt arrives instead of blanking out and filling in later.
    request
        .cancellation
        .set_total(latest.as_ref().and_then(|record| record.expected_total));
    if request.cancellation.is_cancelled() {
        return Err(cancelled(&request, &store));
    }

    // At most two attempts, and one restart from byte zero when the source is
    // not the representation the retained bytes came from. The stream-first
    // scheduler runs every HTTP(S) attempt; FTP/FTPS/SFTP run through the
    // compatibility transport with the same checkpoint/hasher pipeline.
    let mut identity_restarted = false;
    let mut attempts = 0;
    let attempt = loop {
        // A complete retained prefix was already validated against disk in
        // `recover_download`; reuse its verified digest without re-reading.
        if expected_total == Some(recovered.offset) && recovered.extents.is_empty() {
            let digest = recovered
                .verified_digest
                .take()
                .unwrap_or_else(|| format!("{:x}", recovered.hasher.clone().finalize()));
            break AttemptResult {
                headers: ResponseHeaders {
                    status: Some(200),
                    etag: recovered.validator.clone(),
                    content_length: expected_total,
                    content_range: None,
                },
                final_len: recovered.offset,
                digest,
            };
        }
        attempts += 1;
        let attempt_hasher = std::mem::replace(&mut recovered.hasher, Sha256::new());
        let attempt_extents = std::mem::take(&mut recovered.extents);
        let attempt_outcome = if is_compat {
            perform_compatibility_attempt(
                &request,
                &store,
                &recovered.file,
                recovered.offset,
                expected_total,
                attempt_hasher,
                faults,
            )
        } else {
            perform_scheduled_attempt(
                &request,
                &store,
                &recovered.file,
                recovered.offset,
                attempt_extents,
                recovered.validator.as_deref(),
                expected_total,
                attempt_hasher,
                identity_restarted,
                faults,
            )
        };
        let failure = match attempt_outcome {
            Ok(attempt) => break attempt,
            Err(failure) => failure,
        };
        match failure {
            CallbackFailure::RestartRequired if !identity_restarted && attempts < 2 => {
                identity_restarted = true;
                recovered = RecoveredStaging {
                    file: store
                        .reset()
                        .map_err(|error| storage_error(&store, error))?,
                    offset: 0,
                    extents: Vec::new(),
                    validator: None,
                    hasher: Sha256::new(),
                    verified_digest: None,
                };
                expected_total = None;
                request.cancellation.set_received(0);
            }
            CallbackFailure::Transport(_) if attempts < 2 => {
                // Resume from the committed prefix + extents, or from zero when there is none.
                let latest = store
                    .latest()
                    .map_err(|error| storage_error(&store, error))?;
                recovered = recover_download(&store, latest.as_ref(), is_compat)?;
                expected_total = latest
                    .as_ref()
                    .filter(|_| recovered.has_retained_bytes())
                    .and_then(|record| record.expected_total);
                request
                    .cancellation
                    .set_received(recovered.retained_bytes());
            }
            failure => return Err(map_attempt_failure(&request, &store, failure)),
        }
    };

    // Trim any stale bytes left past `final_len` by an earlier retry, clear the
    // NTFS sparse staging flag before publication (best-effort, FP-148), then
    // sync and publish with the single-pass verified digest (D10).
    recovered
        .file
        .set_len(attempt.final_len)
        .map_err(|error| storage_detail(&store, error))?;
    let _ = fetchpath_storage::set_sparse(&recovered.file, false);
    store
        .sync_payload(&mut recovered.file, faults)
        .map_err(|error| storage_detail(&store, error))?;
    drop(recovered.file);
    let digest = attempt.digest;
    if let Some(expected) = mismatch(&request, &digest) {
        // Known-bad bytes are discarded, not retained for a resume to build on.
        let staging = store
            .remove_all()
            .err()
            .map(|_| store.staging().to_path_buf());
        return Err(DownloadError::ChecksumMismatch {
            expected,
            observed: digest,
            published: None,
            staging,
        });
    }
    // `attempt.headers.etag` carries the already-validated strong validator
    // from `fetchpath-http` (either a strong ETag or an RFC 9110 strong Last-Modified).
    let response_validator = attempt.headers.etag.clone();
    let expected_total = response_total(&attempt.headers, attempt.final_len);
    let mut intent = CheckpointRecord::downloading(
        key,
        attempt.final_len,
        digest,
        response_validator,
        expected_total,
    );
    intent.phase = CheckpointPhase::PublicationIntent;
    let intent = store
        .commit(intent, faults)
        .map_err(|error| storage_detail(&store, error))?;
    publish_verified(&request, &store, &intent, faults)
}

struct RecoveredStaging {
    file: File,
    offset: u64,
    extents: Vec<CompletedExtent>,
    validator: Option<String>,
    hasher: Sha256,
    verified_digest: Option<String>,
}

impl RecoveredStaging {
    fn retained_bytes(&self) -> u64 {
        self.offset
            + self
                .extents
                .iter()
                .map(|extent| extent.end.saturating_sub(extent.start))
                .sum::<u64>()
    }

    fn has_retained_bytes(&self) -> bool {
        self.offset > 0 || !self.extents.is_empty()
    }
}

fn recover_download(
    store: &CheckpointStore,
    latest: Option<&CheckpointRecord>,
    allow_without_etag: bool,
) -> Result<RecoveredStaging, DownloadError> {
    let empty = |file| RecoveredStaging {
        file,
        offset: 0,
        extents: Vec::new(),
        validator: None,
        hasher: Sha256::new(),
        verified_digest: None,
    };
    let Some(record) = latest else {
        return store
            .reset()
            .map(empty)
            .map_err(|error| storage_error(store, error));
    };
    let validated = if record.phase == CheckpointPhase::Downloading
        && (record.strong_etag.is_some()
            || (allow_without_etag && record.committed_len > 0 && record.expected_total.is_some()))
    {
        store
            .validate_staging_state(record)
            .map_err(|error| storage_error(store, error))?
    } else {
        None
    };
    let Some(validated) = validated else {
        return store
            .reset()
            .map(empty)
            .map_err(|error| storage_error(store, error));
    };
    store
        .open_staging()
        .map(|file| RecoveredStaging {
            file,
            offset: record.committed_len,
            extents: validated.extents,
            validator: record.strong_etag.clone(),
            hasher: validated.prefix_hasher,
            verified_digest: Some(record.local_sha256.clone()),
        })
        .map_err(|error| storage_error(store, error))
}

fn url_has_userinfo(url: &str) -> bool {
    let Some((_, rest)) = url.split_once("://") else {
        return false;
    };
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    rest[..authority_end].contains('@')
}

/// Downloads the file, or the missing gaps after `offset` and `initial_extents`,
/// with the stream-first scheduler. Lanes deliver bytes out of order; they are
/// written where they belong and folded into the prefix digest and v2 extent
/// checkpoints asynchronously on the commit/hasher worker thread (FP-146, FP-147).
#[allow(clippy::too_many_arguments)]
fn perform_scheduled_attempt(
    request: &DownloadRequest,
    store: &CheckpointStore,
    file: &File,
    offset: u64,
    initial_extents: Vec<CompletedExtent>,
    validator: Option<&str>,
    expected_total: Option<u64>,
    initial_hasher: Sha256,
    plain_restart: bool,
    faults: &dyn FaultInjector,
) -> Result<AttemptResult, CallbackFailure> {
    let mut limits = TransferLimits::default();
    if let Some(connections) = request.max_connections {
        limits.max_concurrency = connections.clamp(1, limits.max_active_requests);
    }
    if plain_restart && offset == 0 && initial_extents.is_empty() {
        // Restarting after an identity change: one plain GET, no ranges. A
        // later attempt that resumes from a checkpoint asks for a range again.
        limits.scheduler = Scheduler::Plain;
    } else {
        // Best-effort NTFS sparse staging avoids synchronous VDL zero-fill when
        // out-of-order range segments land ahead of the current prefix (FP-148).
        let _ = fetchpath_storage::set_sparse(file, true);
    }
    let context = HttpRequestContext {
        cookie_lines: request.context.cookie_lines.clone(),
        referer: request.context.referer.clone(),
        user_agent: request.context.user_agent.clone(),
        custom_headers: request.context.custom_headers.clone(),
        proxy: request.context.proxy.clone(),
        http2_prior_knowledge: false,
        pacer: request.pacer.clone(),
        // Defense in depth: never pass a shared pool partition when the core
        // RequestContext carries cookies, referer, custom headers, a proxy, or
        // URL userinfo.
        pool: (request.context.is_credential_free()
            && !request.context.has_proxy()
            && !url_has_userinfo(&request.url))
        .then(|| request.pool.clone())
        .flatten(),
        ..HttpRequestContext::default()
    };
    let extent_ranges: Vec<(u64, u64)> = initial_extents
        .iter()
        .map(|extent| (extent.start, extent.end))
        .collect();
    let has_retained = offset > 0 || !extent_ranges.is_empty();
    let resume = match (has_retained, validator) {
        (true, Some(strong_etag)) => Some(ResumePoint {
            offset,
            strong_etag: strong_etag.to_owned(),
            expected_total,
            completed_extents: extent_ranges.clone(),
        }),
        _ => None,
    };
    let accepted = RefCell::new(PrefixTracker::with_extents(offset, &extent_ranges));
    let initial_written = accepted.borrow().written();
    let key = source_key_with_context(&request.url, &request.context.fingerprint());
    let commit_queue = CommitQueue::new(offset, initial_written);
    let write_queue = WriteQueue::new(offset, &extent_ranges, DEFAULT_WRITE_QUEUE_BUDGET);
    let coalescer = RefCell::new(LaneCoalescer::new(&write_queue, COALESCE_FLUSH_BYTES));
    // The validator and total the newest chunk carried, shared with the disk
    // writer thread for periodic v2 checkpoint commits.
    let identity = Mutex::new((validator.map(str::to_owned), expected_total));

    let result = std::thread::scope(|scope| {
        let commit_worker = scope
            .spawn(|| commit_queue.run(store, offset, initial_hasher, initial_extents, faults));
        let write_worker = scope.spawn(|| {
            write_queue.run(
                store,
                file,
                &commit_queue,
                &identity,
                key.clone(),
                HASH_PIPELINE_BYTES,
                CHECKPOINT_BYTES,
                CHECKPOINT_INTERVAL,
                faults,
            )
        });
        let result = transfer_resumable(
            &request.url,
            &context,
            limits,
            http_budget(),
            request.cancellation.segment_monitor(),
            resume.as_ref(),
            || request.cancellation.is_cancelled(),
            |chunk: Chunk<'_>| {
                if write_queue.failed() {
                    write_queue.check_error()?;
                }
                if commit_queue.failed() {
                    commit_queue.check_error()?;
                }
                if let Some(etag) = chunk.strong_etag {
                    let mut id = identity.lock().expect("identity lock poisoned");
                    if id.0.as_deref() != Some(etag) {
                        id.0 = Some(etag.to_owned());
                    }
                    id.1 = chunk.total_bytes.or(id.1);
                }
                let mut accepted = accepted.borrow_mut();
                accepted.check(chunk.offset, chunk.bytes.len())?;
                coalescer
                    .borrow_mut()
                    .enqueue(chunk.offset, chunk.bytes, &|| {
                        request.cancellation.is_cancelled()
                    })?;
                accepted.record(chunk.offset, chunk.bytes.len())?;
                request.cancellation.set_received(accepted.written());
                request.cancellation.set_total(chunk.total_bytes);
                Ok(())
            },
        );
        // Every lane has stopped by now. Quiesce the disk writer BEFORE closing
        // or finishing the hasher/commit worker so CommitQueue never reads
        // bytes that have not reached the OS file handle.
        let cleanup = request
            .cancellation
            .effective_cleanup(request.cancel_cleanup);
        let remove_cancel =
            request.cancellation.is_cancelled() && cleanup == CancelCleanup::RemoveStaging;
        let retain_cancel = request.cancellation.is_cancelled()
            && cleanup == CancelCleanup::RetainStaging
            && !write_queue.failed()
            && !commit_queue.failed();
        if remove_cancel {
            coalescer.borrow_mut().discard();
            write_queue.abort();
            let _ = write_worker.join();
            commit_queue.abort();
            let _ = commit_worker.join();
        } else if retain_cancel {
            // A pause keeps the staging file: flush all coalesced bytes (including
            // any batch whose backpressure wait was interrupted by cancel) to disk
            // first, then commit both the contiguous prefix and all completed
            // out-of-order extents before closing the commit worker.
            let flush_ok = coalescer.borrow_mut().flush_all(&|| false).is_ok();
            write_queue.close();
            let _ = write_worker.join();
            if flush_ok && !write_queue.failed() {
                let (prefix, written, extents) = write_queue.on_disk_snapshot();
                let (etag, total) = identity.lock().expect("identity lock poisoned").clone();
                if let Some(etag) = etag
                    && (prefix > commit_queue.committed()
                        || written > commit_queue.committed_bytes())
                {
                    commit_queue.submit_commit(CommitRequest {
                        prefix,
                        extents,
                        source_key: key.clone(),
                        strong_etag: Some(etag),
                        expected_total: total,
                        persist_small_extents: true,
                    });
                }
                commit_queue.close();
            } else {
                commit_queue.abort();
            }
            let _ = commit_worker.join();
        } else if result.is_ok() {
            let flush_ok = coalescer.borrow_mut().flush_all(&|| false).is_ok();
            write_queue.close();
            let _ = write_worker.join();
            if flush_ok && !write_queue.failed() {
                let (prefix, _, _) = write_queue.on_disk_snapshot();
                commit_queue.finish(prefix);
            } else {
                commit_queue.abort();
            }
            let _ = commit_worker.join();
        } else {
            if write_queue.failed() {
                coalescer.borrow_mut().discard();
                write_queue.abort();
            } else {
                let _ = coalescer.borrow_mut().flush_all(&|| false);
                write_queue.close();
            }
            let _ = write_worker.join();
            commit_queue.close();
            let _ = commit_worker.join();
        }
        result
    });

    // All handles, the async disk writer, and the commit worker are quiescent.
    // Removal takes precedence over a concurrent storage error on cancel.
    let cleanup = request
        .cancellation
        .effective_cleanup(request.cancel_cleanup);
    if request.cancellation.is_cancelled() && cleanup == CancelCleanup::RemoveStaging {
        return Err(CallbackFailure::Cancelled);
    }
    if let Some(error) = write_queue.take_error() {
        return Err(CallbackFailure::Storage(error));
    }
    if let Some(error) = commit_queue.take_error() {
        return Err(CallbackFailure::Storage(error));
    }
    if request.cancellation.is_cancelled() && cleanup == CancelCleanup::RetainStaging {
        return Err(CallbackFailure::Cancelled);
    }
    match result {
        Ok(report) => {
            let (prefix, written, _) = write_queue.on_disk_snapshot();
            if prefix != report.bytes
                || written != report.bytes
                || commit_queue.hashed() != report.bytes
            {
                return Err(CallbackFailure::Storage(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "the transfer ended at {} bytes but {} are contiguous, {} written, {} hashed",
                        report.bytes,
                        prefix,
                        written,
                        commit_queue.hashed(),
                    ),
                )));
            }
            let digest = commit_queue.take_final_digest().ok_or_else(|| {
                CallbackFailure::Storage(io::Error::other(
                    "background hasher ended without a final digest",
                ))
            })?;
            Ok(AttemptResult {
                headers: ResponseHeaders {
                    status: Some(200),
                    etag: report.strong_etag,
                    content_length: report.total_bytes,
                    content_range: None,
                },
                final_len: report.bytes,
                digest,
            })
        }
        Err(TransferError::Cancelled) => Err(CallbackFailure::Cancelled),
        Err(TransferError::Sink(error)) => Err(CallbackFailure::Storage(error)),
        Err(TransferError::IdentityChanged(_)) => Err(CallbackFailure::RestartRequired),
        Err(TransferError::Rejected(detail)) => Err(CallbackFailure::Rejected(detail)),
        Err(error) => Err(CallbackFailure::Transport(error.to_string())),
    }
}

fn response_total(headers: &ResponseHeaders, fallback: u64) -> Option<u64> {
    if headers.status == Some(206) {
        headers.content_range.and_then(|range| range.total)
    } else {
        headers.content_length.or(Some(fallback))
    }
}

/// The expected checksum, when one was supplied and `observed` differs from it.
fn mismatch(request: &DownloadRequest, observed: &str) -> Option<String> {
    request
        .expected_sha256
        .as_deref()
        .filter(|expected| !expected.eq_ignore_ascii_case(observed))
        .map(str::to_owned)
}

pub(crate) fn publish(
    request: &DownloadRequest,
    store: &CheckpointStore,
    intent: &CheckpointRecord,
    faults: &dyn FaultInjector,
) -> Result<DownloadedFile, DownloadError> {
    publish_with(request, store, intent, || store.publish(intent, faults))
}

fn publish_verified(
    request: &DownloadRequest,
    store: &CheckpointStore,
    intent: &CheckpointRecord,
    faults: &dyn FaultInjector,
) -> Result<DownloadedFile, DownloadError> {
    publish_with(request, store, intent, || {
        store.publish_verified(intent, faults)
    })
}

fn publish_with(
    request: &DownloadRequest,
    store: &CheckpointStore,
    intent: &CheckpointRecord,
    do_publish: impl FnOnce() -> io::Result<Option<std::path::PathBuf>>,
) -> Result<DownloadedFile, DownloadError> {
    let gate = request.cancellation.publication_gate();
    if request.cancellation.is_cancelled() {
        drop(gate);
        return Err(cancelled(request, store));
    }
    match do_publish() {
        Ok(staging_pending) => {
            request.cancellation.mark_published();
            drop(gate);
            Ok(completed(request, intent, staging_pending))
        }
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            drop(gate);
            let _ = store.remove_all();
            Err(DownloadError::DestinationExists {
                destination: request.destination.clone(),
                staging: store
                    .staging()
                    .exists()
                    .then(|| store.staging().to_path_buf()),
            })
        }
        Err(error) => {
            if request.destination.exists() {
                request.cancellation.mark_published();
            }
            drop(gate);
            Err(storage_detail(store, error))
        }
    }
}

fn completed(
    request: &DownloadRequest,
    record: &CheckpointRecord,
    staging_cleanup_pending: Option<std::path::PathBuf>,
) -> DownloadedFile {
    DownloadedFile {
        destination: request.destination.clone(),
        bytes: record.committed_len,
        observed_sha256: record.local_sha256.clone(),
        staging_cleanup_pending,
    }
}

pub(crate) fn cancelled(request: &DownloadRequest, store: &CheckpointStore) -> DownloadError {
    let staging = match request
        .cancellation
        .effective_cleanup(request.cancel_cleanup)
    {
        CancelCleanup::RetainStaging => store
            .staging()
            .exists()
            .then(|| store.staging().to_path_buf()),
        CancelCleanup::RemoveStaging => {
            let _ = store.remove_all();
            store
                .staging()
                .exists()
                .then(|| store.staging().to_path_buf())
        }
    };
    DownloadError::Cancelled { staging }
}

fn storage_error(store: &CheckpointStore, error: io::Error) -> DownloadError {
    storage_detail(store, error)
}

pub(crate) fn storage_detail(store: &CheckpointStore, error: io::Error) -> DownloadError {
    let detail = if error.kind() == io::ErrorKind::StorageFull {
        crate::DRIVE_FULL.to_owned()
    } else {
        error.to_string()
    };
    DownloadError::Storage {
        path: store.staging().to_path_buf(),
        detail,
        staging: store
            .staging()
            .exists()
            .then(|| store.staging().to_path_buf()),
    }
}

fn map_compat_validation_error(error: TransferError) -> DownloadError {
    match error {
        TransferError::InvalidUrl(_) => DownloadError::InvalidUrl,
        TransferError::Authentication(detail) => DownloadError::SecurityRejected {
            code: "source.authentication_failed",
            detail,
            staging: None,
        },
        TransferError::Certificate(detail) => DownloadError::SecurityRejected {
            code: "source.certificate_untrusted",
            detail,
            staging: None,
        },
        TransferError::HostKey(detail) => DownloadError::SecurityRejected {
            code: "source.host_key_rejected",
            detail,
            staging: None,
        },
        TransferError::Cancelled => DownloadError::Cancelled { staging: None },
        TransferError::ResumeRejected(detail)
        | TransferError::IdentityChanged(detail)
        | TransferError::Rejected(detail)
        | TransferError::Transport(detail) => DownloadError::Transport {
            detail,
            staging: None,
        },
        TransferError::InvalidLimits => DownloadError::Transport {
            detail: "invalid compatibility transfer limits".into(),
            staging: None,
        },
        TransferError::Sink(err) => DownloadError::Storage {
            path: std::path::PathBuf::new(),
            detail: err.to_string(),
            staging: None,
        },
    }
}

/// Runs one FTP, FTPS, or SFTP attempt through `fetchpath-http`'s compatibility
/// transport while sharing `fetchpath-core`'s checkpoint store, single-pass
/// pipelined SHA-256 hasher, bandwidth pacer, and cancellation semantics (FP-154).
fn perform_compatibility_attempt(
    request: &DownloadRequest,
    store: &CheckpointStore,
    file: &File,
    offset: u64,
    expected_total: Option<u64>,
    initial_hasher: Sha256,
    faults: &dyn FaultInjector,
) -> Result<AttemptResult, CallbackFailure> {
    let default_ctx = CompatibilityContext::default();
    let compat_ctx = request.context.compatibility().unwrap_or(&default_ctx);
    let key = source_key_with_context(&request.url, &request.context.fingerprint());
    let commit_queue = CommitQueue::new(offset, offset);
    let written_len = std::cell::Cell::new(offset);
    let observed_total = std::cell::Cell::new(expected_total);
    let last_commit_bytes = std::cell::Cell::new(offset);
    let last_commit_at = std::cell::Cell::new(std::time::Instant::now());
    let size_changed = std::cell::Cell::new(false);
    let sink_storage_error: RefCell<Option<io::Error>> = RefCell::new(None);

    let result = std::thread::scope(|scope| {
        let commit_worker =
            scope.spawn(|| commit_queue.run(store, offset, initial_hasher, Vec::new(), faults));
        let transfer_result = transfer_compatibility(
            &request.url,
            compat_ctx,
            offset,
            || request.cancellation.is_cancelled() || size_changed.get(),
            |chunk: Chunk<'_>| {
                if commit_queue.failed() {
                    commit_queue.check_error()?;
                }
                if let Some(total) = chunk.total_bytes {
                    if offset > 0 && expected_total.is_some_and(|prev| prev != total) {
                        size_changed.set(true);
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "remote file size changed since checkpoint",
                        ));
                    }
                    observed_total.set(Some(total));
                    request.cancellation.set_total(Some(total));
                }
                if let Some(pacer) = request.pacer.as_ref() {
                    pacer.consume(chunk.bytes.len(), &|| request.cancellation.is_cancelled());
                    if request.cancellation.is_cancelled() {
                        return Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"));
                    }
                }
                let current = written_len.get();
                if chunk.offset != current {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!(
                            "non-contiguous compatibility chunk at {} (expected {current})",
                            chunk.offset
                        ),
                    ));
                }
                if let Err(err) = store.write_payload_at(file, chunk.offset, chunk.bytes, faults) {
                    *sink_storage_error.borrow_mut() =
                        Some(io::Error::new(err.kind(), err.to_string()));
                    return Err(err);
                }
                let next_written = current + chunk.bytes.len() as u64;
                written_len.set(next_written);
                request.cancellation.set_received(next_written);
                commit_queue.advance_prefix(next_written);
                let now = std::time::Instant::now();
                if next_written.saturating_sub(last_commit_bytes.get()) >= CHECKPOINT_BYTES
                    && now.duration_since(last_commit_at.get()) >= CHECKPOINT_INTERVAL
                {
                    commit_queue.submit_commit(CommitRequest {
                        prefix: next_written,
                        extents: Vec::new(),
                        source_key: key.clone(),
                        strong_etag: None,
                        expected_total: observed_total.get(),
                        persist_small_extents: false,
                    });
                    last_commit_bytes.set(next_written);
                    last_commit_at.set(now);
                }
                Ok(())
            },
        );

        let final_written = written_len.get();
        let cleanup = request
            .cancellation
            .effective_cleanup(request.cancel_cleanup);
        let remove_cancel =
            request.cancellation.is_cancelled() && cleanup == CancelCleanup::RemoveStaging;
        let retain_cancel = request.cancellation.is_cancelled()
            && cleanup == CancelCleanup::RetainStaging
            && !commit_queue.failed();
        if remove_cancel || size_changed.get() {
            commit_queue.abort();
        } else if transfer_result.is_ok() {
            // A pause that lands after the last byte but before completion
            // still keeps every written byte: the attempt returns Cancelled
            // below, so the next start resumes from this checkpoint instead
            // of the last periodic one.
            if retain_cancel && final_written > commit_queue.committed() {
                commit_queue.submit_commit(CommitRequest {
                    prefix: final_written,
                    extents: Vec::new(),
                    source_key: key.clone(),
                    strong_etag: None,
                    expected_total: observed_total.get(),
                    persist_small_extents: true,
                });
            }
            commit_queue.finish(final_written);
        } else if retain_cancel
            || (matches!(transfer_result, Err(TransferError::Transport(_)))
                && final_written > commit_queue.committed()
                && !commit_queue.failed())
        {
            if final_written > commit_queue.committed() {
                commit_queue.submit_commit(CommitRequest {
                    prefix: final_written,
                    extents: Vec::new(),
                    source_key: key.clone(),
                    strong_etag: None,
                    expected_total: observed_total.get(),
                    persist_small_extents: true,
                });
            }
            commit_queue.close();
        } else {
            commit_queue.close();
        }
        let _ = commit_worker.join();
        transfer_result
    });

    let cleanup = request
        .cancellation
        .effective_cleanup(request.cancel_cleanup);
    if request.cancellation.is_cancelled() && cleanup == CancelCleanup::RemoveStaging {
        return Err(CallbackFailure::Cancelled);
    }
    if size_changed.get() {
        return Err(CallbackFailure::RestartRequired);
    }
    if let Some(error) = sink_storage_error.into_inner() {
        return Err(CallbackFailure::Storage(error));
    }
    if let Some(error) = commit_queue.take_error() {
        return Err(CallbackFailure::Storage(error));
    }
    if request.cancellation.is_cancelled() && cleanup == CancelCleanup::RetainStaging {
        return Err(CallbackFailure::Cancelled);
    }

    match result {
        Ok(report) => {
            let final_written = written_len.get();
            if final_written != report.total_bytes || commit_queue.hashed() != final_written {
                return Err(CallbackFailure::Transport(format!(
                    "compatibility transfer wrote {final_written} bytes, expected {}",
                    report.total_bytes
                )));
            }
            let Some(digest) = commit_queue.take_final_digest() else {
                return Err(CallbackFailure::Transport(
                    "final digest was not produced after compatibility transfer".into(),
                ));
            };
            Ok(AttemptResult {
                headers: ResponseHeaders {
                    status: Some(200),
                    etag: None,
                    content_length: observed_total.get().or(Some(final_written)),
                    content_range: None,
                },
                final_len: final_written,
                digest,
            })
        }
        Err(TransferError::Cancelled) => Err(CallbackFailure::Cancelled),
        Err(TransferError::ResumeRejected(_) | TransferError::IdentityChanged(_)) => {
            Err(CallbackFailure::RestartRequired)
        }
        Err(TransferError::InvalidUrl(detail)) => Err(CallbackFailure::SecurityRejected(
            "input.invalid_url",
            detail,
        )),
        Err(TransferError::Authentication(detail)) => Err(CallbackFailure::SecurityRejected(
            "source.authentication_failed",
            detail,
        )),
        Err(TransferError::Certificate(detail)) => Err(CallbackFailure::SecurityRejected(
            "source.certificate_untrusted",
            detail,
        )),
        Err(TransferError::HostKey(detail)) => Err(CallbackFailure::SecurityRejected(
            "source.host_key_rejected",
            detail,
        )),
        Err(TransferError::Rejected(detail)) => Err(CallbackFailure::Rejected(detail)),
        Err(TransferError::InvalidLimits) => {
            Err(CallbackFailure::Rejected("invalid transfer limits".into()))
        }
        Err(TransferError::Transport(detail)) => Err(CallbackFailure::Transport(detail)),
        Err(TransferError::Sink(error)) => Err(CallbackFailure::Storage(error)),
    }
}

fn map_attempt_failure(
    request: &DownloadRequest,
    store: &CheckpointStore,
    failure: CallbackFailure,
) -> DownloadError {
    match failure {
        CallbackFailure::Cancelled => cancelled(request, store),
        CallbackFailure::RestartRequired => {
            let _ = store.remove_all();
            DownloadError::Transport {
                detail: "source refused a safe byte-zero restart".into(),
                staging: store
                    .staging()
                    .exists()
                    .then(|| store.staging().to_path_buf()),
            }
        }
        CallbackFailure::SecurityRejected(code, detail) => {
            let reusable = store.latest().ok().flatten().is_some();
            if !reusable {
                let _ = store.remove_all();
            }
            DownloadError::SecurityRejected {
                code,
                detail,
                staging: store
                    .staging()
                    .exists()
                    .then(|| store.staging().to_path_buf()),
            }
        }
        CallbackFailure::Transport(detail) | CallbackFailure::Rejected(detail) => {
            let reusable = store.latest().ok().flatten().is_some();
            if !reusable {
                let _ = store.remove_all();
            }
            DownloadError::Transport {
                detail,
                staging: store
                    .staging()
                    .exists()
                    .then(|| store.staging().to_path_buf()),
            }
        }
        CallbackFailure::Storage(error) => storage_detail(store, error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{CancelCleanup, CancellationToken};
    use fetchpath_storage::{FaultPoint, NoFaults};
    use sha2::{Digest, Sha256};
    use std::fs;
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::path::PathBuf;
    use std::sync::{Arc, Mutex};
    use std::thread;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    #[derive(Clone)]
    enum Reply {
        Full {
            body: Vec<u8>,
            etag: &'static str,
        },
        Range {
            body: Vec<u8>,
            etag: &'static str,
            truncate: bool,
        },
    }

    struct FailOnce(Mutex<Option<FaultPoint>>);

    impl FaultInjector for FailOnce {
        fn check(&self, point: FaultPoint) -> io::Result<()> {
            let mut selected = self.0.lock().unwrap();
            if selected.as_ref() == Some(&point) {
                *selected = None;
                return Err(if point == FaultPoint::PayloadWrite {
                    io::Error::new(io::ErrorKind::StorageFull, "injected disk full")
                } else {
                    io::Error::other("injected fault")
                });
            }
            Ok(())
        }
    }

    fn temp_dir(label: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "fetchpath-resume-{label}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&path).unwrap();
        path
    }

    fn request(url: String, destination: PathBuf) -> DownloadRequest {
        DownloadRequest {
            url,
            destination,
            cancellation: CancellationToken::default(),
            cancel_cleanup: CancelCleanup::RemoveStaging,
            context: crate::RequestContext::default(),
            expected_sha256: None,
            max_connections: None,
            pacer: None,
            pool: None,
        }
    }

    fn read_request(stream: &mut TcpStream) -> String {
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut request = Vec::new();
        let mut buffer = [0_u8; 1024];
        while !request.windows(4).any(|window| window == b"\r\n\r\n") {
            let read = stream.read(&mut buffer).unwrap();
            if read == 0 {
                break;
            }
            request.extend_from_slice(&buffer[..read]);
        }
        String::from_utf8(request).unwrap()
    }

    fn range_start(request: &str) -> Option<usize> {
        request.lines().find_map(|line| {
            let (name, value) = line.split_once(':')?;
            if !name.eq_ignore_ascii_case("range") {
                return None;
            }
            value
                .trim()
                .strip_prefix("bytes=")?
                .strip_suffix('-')?
                .parse()
                .ok()
        })
    }

    fn server(replies: Vec<Reply>) -> (String, Arc<Mutex<Vec<String>>>, thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let captured = Arc::clone(&requests);
        let worker = thread::spawn(move || {
            for reply in replies {
                let (mut stream, _) = listener.accept().unwrap();
                let request = read_request(&mut stream);
                captured.lock().unwrap().push(request.clone());
                let (status, body, etag, content_range, declared_len) = match reply {
                    Reply::Full { body, etag } => {
                        let len = body.len();
                        (200, body, etag, None, len)
                    }
                    Reply::Range {
                        body,
                        etag,
                        truncate,
                    } => {
                        let start = range_start(&request).expect("range request expected");
                        let full_len = body.len();
                        let suffix = body[start..].to_vec();
                        let declared = suffix.len();
                        let sent = if truncate {
                            suffix[..suffix.len() / 2].to_vec()
                        } else {
                            suffix
                        };
                        (
                            206,
                            sent,
                            etag,
                            Some(format!("bytes {start}-{}/{full_len}", full_len - 1)),
                            declared,
                        )
                    }
                };
                let mut headers = format!(
                    "HTTP/1.1 {status} Test\r\nETag: {etag}\r\nContent-Length: {declared_len}\r\nConnection: close\r\n"
                );
                if let Some(content_range) = content_range {
                    headers.push_str(&format!("Content-Range: {content_range}\r\n"));
                }
                headers.push_str("\r\n");
                let _ = stream.write_all(headers.as_bytes());
                for chunk in body.chunks(4096) {
                    if stream.write_all(chunk).is_err() {
                        break;
                    }
                }
            }
        });
        (format!("http://{address}/fixture"), requests, worker)
    }

    /// The first range size the adaptive path uses.
    fn segment() -> usize {
        fetchpath_http::TransferLimits::default().min_segment_bytes
    }

    /// One request as a `range_server` behaviour sees it.
    struct Req {
        /// Index of the request, from zero, across all connections.
        index: usize,
        range: Option<(usize, Option<usize>)>,
    }

    /// What to send for one request. Fields default to a healthy 206.
    struct Answer {
        status: u16,
        etag: Option<&'static str>,
        /// Content-Range as text, overriding the honest one.
        content_range: Option<String>,
        body: Vec<u8>,
        /// Pause between writes of `chunk` bytes.
        pace: Duration,
        chunk: usize,
        /// Stop sending after this many body bytes, then close.
        cut_after: Option<usize>,
        /// Send this many body bytes, then wait for `hold`'s release.
        hold_after: Option<usize>,
    }

    fn honest(body: &[u8], etag: &'static str, req: &Req) -> Answer {
        match req.range {
            Some((start, end)) => {
                let end = end.unwrap_or(body.len() - 1).min(body.len() - 1);
                Answer {
                    status: 206,
                    etag: Some(etag),
                    content_range: Some(format!("bytes {start}-{end}/{}", body.len())),
                    body: body[start..=end].to_vec(),
                    pace: Duration::ZERO,
                    chunk: 4096,
                    cut_after: None,
                    hold_after: None,
                }
            }
            None => whole(body, etag),
        }
    }

    /// A 200 with the whole body, as a source that ignores ranges sends.
    fn whole(body: &[u8], etag: &'static str) -> Answer {
        Answer {
            status: 200,
            etag: Some(etag),
            content_range: None,
            body: body.to_vec(),
            pace: Duration::ZERO,
            chunk: 4096,
            cut_after: None,
            hold_after: None,
        }
    }

    struct RangeServer {
        url: String,
        requests: Arc<Mutex<Vec<String>>>,
        stop: Arc<std::sync::atomic::AtomicBool>,
        /// Lets answers that `hold_after` continue.
        release: Arc<std::sync::atomic::AtomicBool>,
        worker: Option<thread::JoinHandle<()>>,
    }

    impl RangeServer {
        fn requests(&self) -> Vec<String> {
            self.requests.lock().unwrap().clone()
        }
    }

    impl Drop for RangeServer {
        fn drop(&mut self) {
            self.stop.store(true, std::sync::atomic::Ordering::SeqCst);
            if let Some(worker) = self.worker.take() {
                let _ = worker.join();
            }
        }
    }

    /// A server that answers every connection on its own thread, so lanes
    /// can run at once.
    fn range_server(behaviour: impl Fn(&Req) -> Answer + Send + Sync + 'static) -> RangeServer {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let url = format!("http://{}/fixture", listener.local_addr().unwrap());
        let requests = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let behaviour = Arc::new(behaviour);
        let count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let release = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (log, flag, released) = (
            Arc::clone(&requests),
            Arc::clone(&stop),
            Arc::clone(&release),
        );
        let worker = thread::spawn(move || {
            let mut handlers = Vec::new();
            while !flag.load(std::sync::atomic::Ordering::SeqCst) {
                let Ok((mut stream, _)) = listener.accept() else {
                    thread::sleep(Duration::from_millis(2));
                    continue;
                };
                let (behaviour, log, count, flag, released) = (
                    Arc::clone(&behaviour),
                    Arc::clone(&log),
                    Arc::clone(&count),
                    Arc::clone(&flag),
                    Arc::clone(&released),
                );
                handlers.push(thread::spawn(move || {
                    stream.set_nonblocking(false).unwrap();
                    let Some(text) = try_read_request(&mut stream) else {
                        return;
                    };
                    let req = Req {
                        index: count.fetch_add(1, std::sync::atomic::Ordering::SeqCst),
                        range: parse_range(&text),
                    };
                    log.lock().unwrap().push(text);
                    let answer = behaviour(&req);
                    let reason = if answer.status == 206 {
                        "Partial Content"
                    } else {
                        "Test"
                    };
                    let mut head = format!(
                        "HTTP/1.1 {} {reason}\r\nContent-Length: {}\r\nConnection: close\r\n",
                        answer.status,
                        answer.body.len()
                    );
                    if let Some(etag) = answer.etag {
                        head.push_str(&format!("ETag: {etag}\r\n"));
                    }
                    if let Some(range) = &answer.content_range {
                        head.push_str(&format!("Content-Range: {range}\r\n"));
                    }
                    head.push_str("\r\n");
                    if stream.write_all(head.as_bytes()).is_err() {
                        return;
                    }
                    let limit = answer.cut_after.unwrap_or(answer.body.len());
                    for (index, chunk) in answer.body[..limit.min(answer.body.len())]
                        .chunks(answer.chunk)
                        .enumerate()
                    {
                        if flag.load(std::sync::atomic::Ordering::SeqCst) {
                            return;
                        }
                        if let Some(hold) = answer.hold_after
                            && index * answer.chunk >= hold
                        {
                            while !flag.load(std::sync::atomic::Ordering::SeqCst)
                                && !released.load(std::sync::atomic::Ordering::SeqCst)
                            {
                                thread::sleep(Duration::from_millis(2));
                            }
                        }
                        if stream.write_all(chunk).is_err() {
                            return;
                        }
                        if !answer.pace.is_zero() {
                            thread::sleep(answer.pace);
                        }
                    }
                }));
            }
            for handler in handlers {
                let _ = handler.join();
            }
        });
        RangeServer {
            url,
            requests,
            stop,
            release,
            worker: Some(worker),
        }
    }

    fn try_read_request(stream: &mut TcpStream) -> Option<String> {
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut request = Vec::new();
        let mut buffer = [0_u8; 1024];
        while !request.windows(4).any(|window| window == b"\r\n\r\n") {
            match stream.read(&mut buffer) {
                Ok(0) | Err(_) => return None,
                Ok(read) => request.extend_from_slice(&buffer[..read]),
            }
        }
        String::from_utf8(request).ok()
    }

    fn parse_range(request: &str) -> Option<(usize, Option<usize>)> {
        request.lines().find_map(|line| {
            let (name, value) = line.split_once(':')?;
            if !name.eq_ignore_ascii_case("range") {
                return None;
            }
            let (start, end) = value.trim().strip_prefix("bytes=")?.split_once('-')?;
            Some((start.parse().ok()?, end.parse().ok()))
        })
    }

    fn seed_checkpoint(url: &str, destination: &std::path::Path, body: &[u8], len: usize) {
        let key = crate::checkpoint::source_key(url);
        let store = CheckpointStore::new(destination, &key).unwrap();
        fs::write(store.staging(), &body[..len]).unwrap();
        let record = CheckpointRecord::downloading(
            key,
            len as u64,
            format!("{:x}", Sha256::digest(&body[..len])),
            Some("\"v1\"".into()),
            Some(body.len() as u64),
        );
        store.commit(record, &NoFaults).unwrap();
    }

    #[test]
    fn restart_reuses_only_a_matching_strong_validator_range() {
        let dir = temp_dir("matching-range");
        let destination = dir.join("file.bin");
        let body = vec![42; 192 * 1024];
        let (url, requests, worker) = server(vec![Reply::Range {
            body: body.clone(),
            etag: "\"v1\"",
            truncate: false,
        }]);
        seed_checkpoint(&url, &destination, &body, 96 * 1024);

        let done = download(request(url, destination.clone())).unwrap();
        worker.join().unwrap();
        assert_eq!(done.bytes, body.len() as u64);
        assert_eq!(fs::read(&destination).unwrap(), body);
        assert!(requests.lock().unwrap()[0].contains("Range: bytes=98304-"));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn changed_etag_forces_a_clean_full_restart() {
        let dir = temp_dir("changed-etag");
        let destination = dir.join("file.bin");
        let old_body = vec![1; 128 * 1024];
        let new_body = vec![2; 160 * 1024];
        let (url, requests, worker) = server(vec![
            Reply::Full {
                body: new_body.clone(),
                etag: "\"v2\"",
            },
            Reply::Full {
                body: new_body.clone(),
                etag: "\"v2\"",
            },
        ]);
        seed_checkpoint(&url, &destination, &old_body, 96 * 1024);

        let done = download(request(url, destination.clone())).unwrap();
        worker.join().unwrap();
        assert_eq!(done.bytes, new_body.len() as u64);
        assert_eq!(fs::read(&destination).unwrap(), new_body);
        let requests = requests.lock().unwrap();
        assert!(requests[0].contains("Range: bytes=98304-"));
        assert!(!requests[1].contains("Range:"));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn range_refusal_forces_a_clean_full_restart() {
        let dir = temp_dir("range-refused");
        let destination = dir.join("file.bin");
        let body = vec![3; 160 * 1024];
        let (url, requests, worker) = server(vec![
            Reply::Full {
                body: body.clone(),
                etag: "\"v1\"",
            },
            Reply::Full {
                body: body.clone(),
                etag: "\"v1\"",
            },
        ]);
        seed_checkpoint(&url, &destination, &body, 96 * 1024);

        download(request(url, destination.clone())).unwrap();
        worker.join().unwrap();
        let requests = requests.lock().unwrap();
        assert!(requests[0].contains("Range: bytes=98304-"));
        assert!(!requests[1].contains("Range:"));
        assert_eq!(fs::read(&destination).unwrap(), body);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn truncated_resume_never_publishes_and_keeps_the_last_checkpoint() {
        let dir = temp_dir("truncated-range");
        let destination = dir.join("file.bin");
        let body = vec![4; 160 * 1024];
        let (url, _, worker) = server(vec![Reply::Range {
            body: body.clone(),
            etag: "\"v1\"",
            truncate: true,
        }]);
        seed_checkpoint(&url, &destination, &body, 96 * 1024);
        let key = crate::checkpoint::source_key(&url);
        let store = CheckpointStore::new(&destination, &key).unwrap();

        assert!(matches!(
            download(request(url, destination.clone())),
            Err(DownloadError::Transport {
                staging: Some(_),
                ..
            })
        ));
        worker.join().unwrap();
        assert!(!destination.exists());
        let checkpoint = store.latest().unwrap().unwrap();
        assert_eq!(checkpoint.committed_len, 96 * 1024);
        assert!(store.validate_staging(&checkpoint).unwrap());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn injected_disk_full_flush_and_commit_faults_never_publish() {
        for point in [
            FaultPoint::PayloadWrite,
            FaultPoint::PayloadFlush,
            FaultPoint::MetadataCommit,
        ] {
            let dir = temp_dir("io-fault");
            let destination = dir.join("file.bin");
            let body = vec![5; 8 * 1024];
            let (url, _, worker) = server(vec![Reply::Full {
                body,
                etag: "\"v1\"",
            }]);
            let faults = FailOnce(Mutex::new(Some(point)));
            let error = download_with_faults(request(url, destination.clone()), &faults)
                .unwrap_err()
                .to_string();
            if matches!(point, FaultPoint::PayloadWrite) {
                assert!(error.starts_with("storage.disk_full at "), "{error}");
            }
            worker.join().unwrap();
            assert!(!destination.exists());
            fs::remove_dir_all(dir).unwrap();
        }
    }

    fn sha256_hex(bytes: &[u8]) -> String {
        use sha2::{Digest, Sha256};
        format!("{:x}", Sha256::digest(bytes))
    }

    fn checked(url: String, destination: PathBuf, expected: &str) -> DownloadRequest {
        DownloadRequest {
            expected_sha256: Some(expected.to_owned()),
            ..request(url, destination)
        }
    }

    #[test]
    fn a_matching_checksum_publishes() {
        let dir = temp_dir("checksum-match");
        let destination = dir.join("file.bin");
        let body = vec![3; 20 * 1024];
        let (url, _, worker) = server(vec![Reply::Full {
            body: body.clone(),
            etag: "\"v1\"",
        }]);
        let done = download(checked(url, destination.clone(), &sha256_hex(&body))).unwrap();
        worker.join().unwrap();
        assert_eq!(done.observed_sha256, sha256_hex(&body));
        assert_eq!(fs::read(&destination).unwrap(), body);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_mismatched_checksum_publishes_nothing_and_discards_the_bad_bytes() {
        let dir = temp_dir("checksum-mismatch");
        let destination = dir.join("file.bin");
        let body = vec![4; 20 * 1024];
        let (url, _, worker) = server(vec![Reply::Full {
            body: body.clone(),
            etag: "\"v1\"",
        }]);
        let wrong = sha256_hex(b"something else");
        let error = download(checked(url, destination.clone(), &wrong)).unwrap_err();
        worker.join().unwrap();
        match error {
            DownloadError::ChecksumMismatch {
                expected,
                observed,
                published,
                staging,
            } => {
                assert_eq!(expected, wrong);
                assert_eq!(observed, sha256_hex(&body));
                assert_eq!(published, None);
                assert_eq!(staging, None);
            }
            other => panic!("expected a checksum mismatch, got {other:?}"),
        }
        assert!(!destination.exists());
        // Known-bad bytes are not kept for a resume to build on.
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 0);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_pending_publication_is_checked_before_it_is_completed_on_recovery() {
        let dir = temp_dir("checksum-pending");
        let destination = dir.join("file.bin");
        let body = vec![5; 8 * 1024];
        let (url, _, worker) = server(vec![Reply::Full {
            body: body.clone(),
            etag: "\"v1\"",
        }]);
        let faults = FailOnce(Mutex::new(Some(FaultPoint::PublicationFence)));
        assert!(download_with_faults(request(url.clone(), destination.clone()), &faults).is_err());
        worker.join().unwrap();
        assert!(
            !destination.exists(),
            "the fence failed, so nothing is published yet"
        );

        let wrong = sha256_hex(b"not these bytes");
        let error = download(checked(url.clone(), destination.clone(), &wrong)).unwrap_err();
        assert!(matches!(
            error,
            DownloadError::ChecksumMismatch {
                published: None,
                ..
            }
        ));
        assert!(!destination.exists());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn an_already_published_file_that_does_not_match_is_reported_not_deleted() {
        let dir = temp_dir("checksum-completed");
        let destination = dir.join("file.bin");
        let body = vec![6; 8 * 1024];
        let (url, _, worker) = server(vec![Reply::Full {
            body: body.clone(),
            etag: "\"v1\"",
        }]);
        let faults = FailOnce(Mutex::new(Some(FaultPoint::PublicationReconcile)));
        assert!(download_with_faults(request(url.clone(), destination.clone()), &faults).is_err());
        worker.join().unwrap();

        let wrong = sha256_hex(b"different");
        let error = download(checked(url, destination.clone(), &wrong)).unwrap_err();
        assert!(matches!(
            error,
            DownloadError::ChecksumMismatch { published: Some(ref path), .. } if path == &destination
        ));
        assert_eq!(
            fs::read(&destination).unwrap(),
            body,
            "a published file is never deleted"
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn restart_reconciles_a_publication_that_crossed_the_fence() {
        let dir = temp_dir("publication-restart");
        let destination = dir.join("file.bin");
        let body = vec![6; 8 * 1024];
        let (url, _, worker) = server(vec![Reply::Full {
            body: body.clone(),
            etag: "\"v1\"",
        }]);
        let faults = FailOnce(Mutex::new(Some(FaultPoint::PublicationReconcile)));
        assert!(download_with_faults(request(url.clone(), destination.clone()), &faults).is_err());
        worker.join().unwrap();
        assert_eq!(fs::read(&destination).unwrap(), body);

        let recovered = download(request(url, destination.clone())).unwrap();
        assert_eq!(recovered.bytes, body.len() as u64);
        assert_eq!(fs::read(&destination).unwrap(), body);
        fs::remove_dir_all(dir).unwrap();
    }

    fn patterned(len: usize) -> Vec<u8> {
        (0..len).map(|index| (index % 251) as u8).collect()
    }

    #[test]
    fn parallel_ranges_reassemble_under_the_core_publication_contract() {
        let dir = temp_dir("parallel-ranges");
        let destination = dir.join("file.bin");
        let body = patterned(6 * segment());
        let served = body.clone();
        let server = range_server(move |req| {
            let mut answer = honest(&served, "\"adaptive-v1\"", req);
            // About 30 MB/s per lane, so lanes overlap.
            answer.pace = Duration::from_millis(2);
            answer.chunk = 64 * 1024;
            answer
        });

        let done = download(request(server.url.clone(), destination.clone())).unwrap();

        assert_eq!(done.bytes, body.len() as u64);
        assert_eq!(fs::read(&destination).unwrap(), body);
        let requests = server.requests();
        assert!(
            requests[0].contains("Range: bytes=0-\r\n"),
            "no probe: the first request already asks for the file"
        );
        assert!(requests.len() > 1, "the file came on several lanes");
        assert!(
            requests[1..]
                .iter()
                .all(|request| request.contains("If-Range: \"adaptive-v1\"")),
            "every later range carries the validator"
        );
        let mut ranges: Vec<(usize, usize)> = requests[1..]
            .iter()
            .map(|request| {
                let (start, end) = parse_range(request).unwrap();
                (start, end.expect("later ranges are exact"))
            })
            .collect();
        ranges.sort_unstable();
        for pair in ranges.windows(2) {
            assert!(pair[0].1 < pair[1].0, "ranges do not overlap: {pair:?}");
        }
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn segments_in_flight_are_observable_and_cleared_when_written() {
        let dir = temp_dir("adaptive-segments");
        let destination = dir.join("file.bin");
        let body = patterned(5 * segment());
        let served = body.clone();
        let server = range_server(move |req| {
            let mut answer = honest(&served, "\"segments-v1\"", req);
            answer.pace = Duration::from_millis(2);
            answer.chunk = 64 * 1024;
            if req.range.is_some_and(|(start, _)| start > 0) {
                // A later range stops half way until the test has looked.
                answer.hold_after = Some(answer.body.len() / 2);
            }
            answer
        });

        let download_request = request(server.url.clone(), destination.clone());
        let token = download_request.cancellation.clone();
        let worker = thread::spawn(move || download(download_request));
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        let observed = loop {
            let segments = token.segment_monitor().snapshot();
            if segments
                .iter()
                .any(|range| range.start > 0 && range.received > 0)
            {
                break segments;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "segment progress never observed"
            );
            thread::sleep(Duration::from_millis(5));
        };
        let held = observed
            .iter()
            .find(|range| range.start > 0 && range.received > 0)
            .unwrap();
        assert!(held.end < body.len() as u64);
        // Written bytes count as received; the prefix is the contiguous part.
        assert!(token.received() <= body.len() as u64);
        server
            .release
            .store(true, std::sync::atomic::Ordering::SeqCst);

        let done = worker.join().unwrap().unwrap();
        assert_eq!(done.bytes, body.len() as u64);
        assert_eq!(fs::read(&destination).unwrap(), body);
        assert!(token.segment_monitor().snapshot().is_empty());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_resume_of_a_large_remainder_uses_ranges() {
        let dir = temp_dir("resume-ranges");
        let destination = dir.join("file.bin");
        let body = patterned(12 * segment());
        let served = body.clone();
        let server = range_server(move |req| {
            let mut answer = honest(&served, "\"v1\"", req);
            // About 30 MB/s per lane, so the controller widens before the
            // first lane finishes the remainder.
            answer.pace = Duration::from_millis(2);
            answer.chunk = 64 * 1024;
            answer
        });
        seed_checkpoint(&server.url, &destination, &body, 2 * segment());

        let done = download(request(server.url.clone(), destination.clone())).unwrap();

        assert_eq!(done.bytes, body.len() as u64);
        assert_eq!(fs::read(&destination).unwrap(), body);
        let requests = server.requests();
        assert!(requests[0].contains(&format!("Range: bytes={}-\r\n", 2 * segment())));
        assert!(requests[0].contains("If-Range: \"v1\""));
        assert!(requests.len() > 1, "the remainder was split over lanes");
        fs::remove_dir_all(dir).unwrap();
    }

    fn seed_with_total(
        url: &str,
        destination: &std::path::Path,
        body: &[u8],
        len: usize,
        total: Option<u64>,
    ) {
        let key = crate::checkpoint::source_key(url);
        let store = CheckpointStore::new(destination, &key).unwrap();
        fs::write(store.staging(), &body[..len]).unwrap();
        let record = CheckpointRecord::downloading(
            key,
            len as u64,
            format!("{:x}", Sha256::digest(&body[..len])),
            Some("\"v1\"".into()),
            total,
        );
        store.commit(record, &NoFaults).unwrap();
    }

    #[test]
    fn a_total_that_differs_from_the_checkpoint_restarts_from_zero() {
        let dir = temp_dir("resume-total");
        let destination = dir.join("file.bin");
        let body = patterned(200 * 1024);
        let served = body.clone();
        let server = range_server(move |req| honest(&served, "\"v1\"", req));
        // The checkpoint remembers a different length, same validator.
        seed_with_total(
            &server.url,
            &destination,
            &body,
            96 * 1024,
            Some(body.len() as u64 + 1),
        );

        let done = download(request(server.url.clone(), destination.clone())).unwrap();

        assert_eq!(done.bytes, body.len() as u64);
        assert_eq!(fs::read(&destination).unwrap(), body);
        let requests = server.requests();
        assert_eq!(requests.len(), 2);
        assert!(requests[0].contains("Range: bytes=98304-"));
        assert!(
            !requests[1].contains("Range:"),
            "the restart is a plain request from zero"
        );
        fs::remove_dir_all(dir).unwrap();
    }

    /// Notes whether the checkpoint metadata still existed when the first
    /// payload byte was about to be written.
    struct ProbeFirstWrite {
        store: CheckpointStore,
        metadata_at_first_write: Mutex<Option<bool>>,
    }

    impl FaultInjector for ProbeFirstWrite {
        fn check(&self, point: FaultPoint) -> io::Result<()> {
            if point == FaultPoint::PayloadWrite {
                self.metadata_at_first_write
                    .lock()
                    .unwrap()
                    .get_or_insert_with(|| self.store.latest().unwrap().is_some());
            }
            Ok(())
        }
    }

    #[test]
    fn a_200_on_resume_resets_before_any_byte_is_written() {
        let dir = temp_dir("resume-200");
        let destination = dir.join("file.bin");
        let old = vec![1_u8; 160 * 1024];
        let new = vec![2_u8; 160 * 1024];
        let served = new.clone();
        // The source ignores the range and sends the whole (new) file.
        let server = range_server(move |_| whole(&served, "\"v1\""));
        seed_checkpoint(&server.url, &destination, &old, 96 * 1024);
        let key = crate::checkpoint::source_key(&server.url);
        let probe = ProbeFirstWrite {
            store: CheckpointStore::new(&destination, &key).unwrap(),
            metadata_at_first_write: Mutex::new(None),
        };

        download_with_faults(request(server.url.clone(), destination.clone()), &probe).unwrap();

        assert_eq!(fs::read(&destination).unwrap(), new);
        assert_eq!(
            *probe.metadata_at_first_write.lock().unwrap(),
            Some(false),
            "the retained prefix was discarded before the first new byte"
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_dropped_connection_resumes_from_the_committed_prefix() {
        let dir = temp_dir("dropped-connection");
        let destination = dir.join("file.bin");
        let body = patterned(3 * segment());
        let served = body.clone();
        let server = range_server(move |req| {
            if req.index == 0 {
                // A slow 200 that dies after two seconds of data.
                Answer {
                    pace: Duration::from_millis(15),
                    chunk: 16 * 1024,
                    cut_after: Some(segment() * 2 + segment() / 2),
                    ..whole(&served, "\"v1\"")
                }
            } else {
                honest(&served, "\"v1\"", req)
            }
        });

        let done = download(request(server.url.clone(), destination.clone())).unwrap();

        assert_eq!(fs::read(&destination).unwrap(), body);
        assert_eq!(done.bytes, body.len() as u64);
        let requests = server.requests();
        assert_eq!(requests.len(), 2, "one retry");
        let (resumed_at, _) = parse_range(&requests[1]).unwrap();
        assert!(
            resumed_at > 0,
            "the second attempt resumed from a committed prefix"
        );
        assert!(requests[1].contains("If-Range: \"v1\""));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn the_checkpoint_cadence_bounds_what_a_crash_discards() {
        let dir = temp_dir("cadence");
        let destination = dir.join("file.bin");
        // About 1 MiB per second for 4 seconds.
        let body = patterned(4 * segment());
        let served = body.clone();
        let server = range_server(move |_| Answer {
            pace: Duration::from_millis(15),
            chunk: 16 * 1024,
            ..whole(&served, "\"v1\"")
        });
        // A crash: writes start failing 2.6 seconds in, with no orderly stop.
        struct Crash(std::time::Instant);
        impl FaultInjector for Crash {
            fn check(&self, point: FaultPoint) -> io::Result<()> {
                if point == FaultPoint::PayloadWrite
                    && self.0.elapsed() > Duration::from_millis(2600)
                {
                    return Err(io::Error::other("crash"));
                }
                Ok(())
            }
        }
        let download_request = request(server.url.clone(), destination.clone());
        let token = download_request.cancellation.clone();
        let key = crate::checkpoint::source_key(&server.url);
        let result = download_with_faults(download_request, &Crash(std::time::Instant::now()));
        assert!(result.is_err());

        let store = CheckpointStore::new(&destination, &key).unwrap();
        let checkpoint = store.latest().unwrap().expect("a checkpoint was committed");
        let prefix = token.received();
        let lost = prefix - checkpoint.committed_len;
        // Roughly one second of data plus the commit in flight, at 1 MiB/s.
        assert!(
            lost <= 2 * segment() as u64,
            "a crash lost {lost} bytes, more than about two seconds of transfer"
        );
        assert!(checkpoint.committed_len >= segment() as u64 / 2);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_fault_snapshot_counts_completed_out_of_order_writes_before_shutdown() {
        let dir = temp_dir("fault-lanes");
        let destination = dir.join("file.bin");
        // Nonzero bytes distinguish all actual writes from sparse zero-filled holes.
        let body = vec![1; 128 * segment()];
        let server = range_server(move |req| {
            let mut answer = honest(&body, "\"v1\"", req);
            answer.pace = Duration::from_millis(4);
            answer.chunk = 16 * 1024;
            answer
        });
        let download_request = request(server.url.clone(), destination.clone());
        let key = crate::checkpoint::source_key(&server.url);
        struct FaultSnapshot {
            started: std::time::Instant,
            store: CheckpointStore,
            seen: Mutex<Option<(u64, u64, f64)>>,
        }
        impl FaultInjector for FaultSnapshot {
            fn check(&self, point: FaultPoint) -> io::Result<()> {
                let elapsed = self.started.elapsed();
                if point == FaultPoint::PayloadWrite && elapsed > Duration::from_secs(6) {
                    let mut seen = self.seen.lock().unwrap();
                    if seen.is_none() {
                        // Read metadata before graceful thread draining can commit
                        // more. Count every on-disk byte, including retired lanes,
                        // against all durably retained prefix + v2 extent bytes.
                        let committed = self.store.latest()?.map_or(0, |r| r.retained_bytes());
                        let written = fs::read(self.store.staging())?
                            .into_iter()
                            .filter(|byte| *byte == 1)
                            .count() as u64;
                        *seen = Some((written, committed, elapsed.as_secs_f64()));
                    }
                    return Err(io::Error::other("injected write failure"));
                }
                Ok(())
            }
        }
        let fault = FaultSnapshot {
            started: std::time::Instant::now(),
            store: CheckpointStore::new(&destination, &key).unwrap(),
            seen: Mutex::new(None),
        };
        assert!(download_with_faults(download_request, &fault).is_err());
        let (written, committed, seconds) = fault.seen.lock().unwrap().unwrap();
        assert!(committed > 0, "a pre-fault checkpoint was durably recorded");
        let lost = written.saturating_sub(committed);
        let goodput = written as f64 / seconds;
        assert!(
            lost as f64 <= (4.0 * goodput).max(64.0 * 1024.0),
            "lost {lost} bytes at {goodput:.0} B/s"
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn pause_commits_the_prefix_and_resume_continues_from_it() {
        let dir = temp_dir("pause-resume");
        let destination = dir.join("file.bin");
        let body = patterned(8 * segment());
        let served = body.clone();
        let server = range_server(move |req| {
            let mut answer = honest(&served, "\"v1\"", req);
            answer.pace = Duration::from_millis(4);
            answer.chunk = 4096;
            answer
        });
        let mut first = request(server.url.clone(), destination.clone());
        first.cancel_cleanup = CancelCleanup::RetainStaging;
        let token = first.cancellation.clone();
        let worker = thread::spawn(move || download(first));
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        while token.received() < segment() as u64 {
            assert!(std::time::Instant::now() < deadline, "no progress");
            thread::sleep(Duration::from_millis(5));
        }
        let beyond: u64 = {
            let prefix = token.received();
            token
                .segment_monitor()
                .snapshot()
                .iter()
                .filter(|range| range.start >= prefix)
                .map(|range| range.received)
                .sum()
        };
        token.cancel();
        assert!(matches!(
            worker.join().unwrap(),
            Err(DownloadError::Cancelled { staging: Some(_) })
        ));
        // About four seconds of transfer at most sit beyond the prefix.
        assert!(
            beyond <= 6 * segment() as u64,
            "{beyond} bytes beyond the prefix"
        );

        let key = crate::checkpoint::source_key(&server.url);
        let store = CheckpointStore::new(&destination, &key).unwrap();
        let checkpoint = store.latest().unwrap().expect("pause committed the prefix");
        assert!(store.validate_staging(&checkpoint).unwrap());
        assert!(checkpoint.committed_len > 0);
        assert!(!destination.exists());

        let before = server.requests().len();
        let done = download(request(server.url.clone(), destination.clone())).unwrap();
        assert_eq!(done.bytes, body.len() as u64);
        assert_eq!(fs::read(&destination).unwrap(), body);
        let requests = server.requests();
        assert!(requests[before].contains(&format!("Range: bytes={}-", checkpoint.committed_len)));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_cancel_that_removes_staging_leaves_nothing_behind() {
        for _ in 0..3 {
            let dir = temp_dir("cancel-remove");
            let destination = dir.join("file.bin");
            let body = patterned(8 * segment());
            let served = body.clone();
            let server = range_server(move |req| {
                let mut answer = honest(&served, "\"v1\"", req);
                answer.pace = Duration::from_millis(4);
                answer
            });
            let download_request = request(server.url.clone(), destination.clone());
            let token = download_request.cancellation.clone();
            let worker = thread::spawn(move || download(download_request));
            while token.received() < segment() as u64 / 2 {
                thread::sleep(Duration::from_millis(2));
            }
            token.cancel();
            assert!(matches!(
                worker.join().unwrap(),
                Err(DownloadError::Cancelled { staging: None })
            ));
            // The commit thread and the lanes are done: nothing can recreate a
            // checkpoint after the removal.
            assert_eq!(fs::read_dir(&dir).unwrap().count(), 0);
            drop(server);
            fs::remove_dir_all(dir).unwrap();
        }
    }
    #[test]
    fn a_complete_retained_prefix_publishes_without_network_and_checks_its_digest() {
        for wrong_checksum in [false, true] {
            let dir = temp_dir("complete-prefix");
            let destination = dir.join("file.bin");
            let body = patterned(128 * 1024);
            let url = "http://127.0.0.1:1/unreachable";
            seed_with_total(
                url,
                &destination,
                &body,
                body.len(),
                Some(body.len() as u64),
            );
            let expected = if wrong_checksum {
                "0".repeat(64)
            } else {
                sha256_hex(&body)
            };
            let result = download(checked(url.into(), destination.clone(), &expected));
            if wrong_checksum {
                assert!(matches!(
                    result,
                    Err(DownloadError::ChecksumMismatch { .. })
                ));
                assert!(!destination.exists());
            } else {
                assert_eq!(result.unwrap().bytes, body.len() as u64);
                assert_eq!(fs::read(&destination).unwrap(), body);
            }
            fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn removal_cancel_wins_over_a_concurrent_commit_flush_error() {
        struct CancelOnFlush(CancellationToken);
        impl FaultInjector for CancelOnFlush {
            fn check(&self, point: FaultPoint) -> io::Result<()> {
                if point == FaultPoint::PayloadFlush {
                    self.0.cancel();
                    return Err(io::Error::other("commit flush failed during cancel"));
                }
                Ok(())
            }
        }
        let dir = temp_dir("cancel-commit-error");
        let destination = dir.join("file.bin");
        let body = patterned(8 * segment());
        let server = range_server(move |req| {
            let mut answer = honest(&body, "\"v1\"", req);
            answer.pace = Duration::from_millis(4);
            answer.chunk = 4096;
            answer
        });
        let download_request = request(server.url.clone(), destination);
        let fault = CancelOnFlush(download_request.cancellation.clone());
        assert!(matches!(
            download_with_faults(download_request, &fault),
            Err(DownloadError::Cancelled { staging: None })
        ));
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 0);
        fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    fn a_transport_retry_followed_by_an_identity_change_does_not_make_a_third_attempt() {
        let dir = temp_dir("two-attempts");
        let destination = dir.join("file.bin");
        let body = patterned(128 * 1024);
        let served = body.clone();
        let server = range_server(move |req| {
            if req.index < 4 {
                let mut answer = honest(&served, "\"v1\"", req);
                answer.cut_after = Some(0);
                answer
            } else {
                whole(&served, "\"v2\"")
            }
        });
        seed_with_total(
            &server.url,
            &destination,
            &body,
            32 * 1024,
            Some(body.len() as u64),
        );
        assert!(download(request(server.url.clone(), destination.clone())).is_err());
        assert_eq!(
            server.requests().len(),
            5,
            "transport and identity share the attempt cap"
        );
        assert!(!destination.exists());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn out_of_order_extents_survive_pause_and_resume_only_missing_gaps() {
        let dir = temp_dir("pause-v2-extents");
        let destination = dir.join("file.bin");
        let seg = segment();
        let gap = seg / 2;
        let body = patterned(8 * seg);
        let served = body.clone();
        let server = range_server(move |req| {
            let mut answer = honest(&served, "\"v1\"", req);
            answer.chunk = 32 * 1024;
            // Whichever range covers the gap stops before it until the pause,
            // so later bytes always finish out of order however slow the host.
            let start = req.range.map_or(0, |(start, _)| start);
            if (start..start + answer.body.len()).contains(&gap) {
                answer.hold_after = Some((gap - start) / answer.chunk * answer.chunk);
            }
            answer
        });

        let mut first = request(server.url.clone(), destination.clone());
        first.cancel_cleanup = CancelCleanup::RetainStaging;
        let token = first.cancellation.clone();
        let worker = thread::spawn(move || download(first));
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        while token.received() < (3 * seg) as u64 {
            assert!(
                std::time::Instant::now() < deadline,
                "bytes after the gap never arrived"
            );
            thread::sleep(Duration::from_millis(5));
        }
        token.cancel();
        assert!(matches!(
            worker.join().unwrap(),
            Err(DownloadError::Cancelled { staging: Some(_) })
        ));

        let store = CheckpointStore::new(&destination, &crate::checkpoint::source_key(&server.url))
            .unwrap();
        let saved = store
            .latest()
            .unwrap()
            .expect("pause must commit v2 checkpoint");
        assert!(
            !saved.extents.is_empty(),
            "out-of-order extents must be persisted on pause: {saved:?}"
        );
        assert!(saved.retained_bytes() > saved.committed_len);
        assert!(store.validate_staging_state(&saved).unwrap().is_some());

        server
            .release
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let before_resume = server.requests().len();
        let resumed = download(checked(
            server.url.clone(),
            destination.clone(),
            &sha256_hex(&body),
        ))
        .unwrap();
        assert_eq!(resumed.bytes, body.len() as u64);
        assert_eq!(fs::read(&destination).unwrap(), body);

        // Verify post-resume ranged requests never start inside an already-committed extent.
        let post_resume = &server.requests()[before_resume..];
        assert!(!post_resume.is_empty());
        for raw in post_resume {
            if let Some(start) = raw.lines().find_map(|line| {
                let (name, value) = line.split_once(':')?;
                if !name.eq_ignore_ascii_case("range") {
                    return None;
                }
                value
                    .trim()
                    .strip_prefix("bytes=")?
                    .split('-')
                    .next()?
                    .parse::<u64>()
                    .ok()
            }) {
                for extent in &saved.extents {
                    assert!(
                        !(start >= extent.start && start < extent.end),
                        "resume re-requested byte {start} inside retained extent {extent:?}"
                    );
                }
            }
        }
        drop(server);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn resuming_at_zero_with_v2_extents_skips_retained_range_and_restarts_on_etag_change() {
        let seg = segment();
        for etag_changed in [false, true] {
            let dir = temp_dir(if etag_changed {
                "zero-extents-changed"
            } else {
                "zero-extents-same"
            });
            let destination = dir.join("file.bin");
            let old_body = patterned(6 * seg);
            let new_body: Vec<u8> = old_body.iter().map(|b| b.wrapping_add(3)).collect();
            let served = if etag_changed {
                new_body.clone()
            } else {
                old_body.clone()
            };
            let etag = if etag_changed { "\"v2\"" } else { "\"v1\"" };
            let server = range_server(move |req| {
                let mut answer = honest(&served, etag, req);
                answer.chunk = 64 * 1024;
                answer.pace = Duration::from_millis(1);
                answer
            });

            let store =
                CheckpointStore::new(&destination, &crate::checkpoint::source_key(&server.url))
                    .unwrap();
            let file = store.open_staging().unwrap();
            let ext_start = (2 * seg) as u64;
            let ext_end = (4 * seg) as u64;
            store
                .write_payload_at(&file, ext_start, &old_body[2 * seg..4 * seg], &NoFaults)
                .unwrap();
            drop(file);
            let v2 = CheckpointRecord::downloading_with_extents(
                crate::checkpoint::source_key(&server.url),
                0,
                sha256_hex(&[]),
                Some("\"v1\"".into()),
                Some(old_body.len() as u64),
                vec![CompletedExtent {
                    start: ext_start,
                    end: ext_end,
                    sha256: sha256_hex(&old_body[2 * seg..4 * seg]),
                }],
            );
            store.commit(v2, &NoFaults).unwrap();

            let expected = if etag_changed { &new_body } else { &old_body };
            let result = download(checked(
                server.url.clone(),
                destination.clone(),
                &sha256_hex(expected),
            ))
            .unwrap();
            assert_eq!(result.bytes, expected.len() as u64);
            assert_eq!(fs::read(&destination).unwrap(), *expected);
            drop(server);
            fs::remove_dir_all(dir).unwrap();
        }
    }
}
