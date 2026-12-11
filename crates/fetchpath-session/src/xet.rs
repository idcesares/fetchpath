//! Selects the provider path for a public, pinned Hub file download.

use fetchpath_core::fetchpath_cache::{CacheConfig, ContentCache, Provenance};
use fetchpath_core::{DownloadError, DownloadRequest, fetch_single_request};
use fetchpath_providers::{
    Listing, RepoFile, RepoRef, XetAvailability, XetError, XetReconstruction,
};
use std::io;
use std::path::Path;
use std::time::Duration;

pub(crate) fn pinned_file(url: &str) -> Option<RepoRef> {
    if !url.starts_with("https://huggingface.co/") || url.contains(['?', '#']) {
        return None;
    }
    let reference = fetchpath_providers::parse(url)?;
    let prefix = match reference.kind {
        fetchpath_providers::RepoKind::Model => "",
        fetchpath_providers::RepoKind::Dataset => "datasets/",
        fetchpath_providers::RepoKind::Space => "spaces/",
    };
    let expected = format!(
        "https://huggingface.co/{prefix}{}/resolve/{}/",
        reference.repo, reference.revision
    );
    (url.starts_with(&expected)
        && reference.path.is_some()
        && reference.revision.len() == 40
        && reference
            .revision
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit()))
    .then_some(reference)
}

pub(crate) fn try_pinned_file(
    reference: &RepoRef,
    request: &DownloadRequest,
    staging: &Path,
    cache_root: &Path,
    config: CacheConfig,
) -> Result<Option<(u64, String)>, DownloadError> {
    let cancelled = || request.cancellation.is_cancelled();
    if cancelled() {
        return Ok(None);
    }
    let Ok(mut cache) = ContentCache::open(cache_root, config) else {
        return Ok(None);
    };
    let Ok(listing) = fetchpath_providers::resolve_cancellable(reference, cancelled) else {
        return Ok(None);
    };
    if cancelled() {
        return Ok(None);
    }
    let Some(plan) = pinned_plan(
        reference,
        &request.url,
        &listing,
        |reference, commit, file| {
            fetchpath_providers::resolve_xet_reconstruction_cancellable(
                reference, commit, file, cancelled,
            )
        },
    ) else {
        return Ok(None);
    };
    materialize_xet_file(&plan, staging, &mut cache, request)
}

pub(crate) fn pinned_plan(
    reference: &RepoRef,
    url: &str,
    listing: &Listing,
    resolve: impl FnOnce(&RepoRef, &str, &RepoFile) -> XetAvailability,
) -> Option<XetReconstruction> {
    if !listing.commit.eq_ignore_ascii_case(&reference.revision) {
        return None;
    }
    let file = listing.files.iter().find(|file| file.url == url)?;
    file.xet_hash.as_ref()?;
    match resolve(reference, &listing.commit, file) {
        XetAvailability::Ready(plan) if file.size.is_none_or(|size| size == plan.total_bytes) => {
            Some(plan)
        }
        _ => None,
    }
}

/// Reconstructs to an intermediate checkpoint path for queued transfers.
/// Only the file job publishes that path to the requested destination.
pub(crate) fn materialize_xet_file(
    plan: &XetReconstruction,
    staging: &Path,
    cache: &mut ContentCache,
    request: &DownloadRequest,
) -> Result<Option<(u64, String)>, DownloadError> {
    materialize_xet_file_with(plan, staging, cache, request, |url, start, end| {
        fetch_range(request, url, start, end)
    })
}

/// The production (parallel) reconstruction with the range fetch injected, so
/// session tests run the same path as `materialize_xet_file`.
pub(crate) fn materialize_xet_file_with(
    plan: &XetReconstruction,
    staging: &Path,
    cache: &mut ContentCache,
    request: &DownloadRequest,
    fetch_range: impl Fn(&str, u64, u64) -> Result<Vec<u8>, String> + Send + Sync,
) -> Result<Option<(u64, String)>, DownloadError> {
    let cancellation = &request.cancellation;
    if cancellation.is_cancelled() {
        return Ok(None);
    }
    cancellation.set_total(Some(plan.total_bytes));
    let report = fetchpath_providers::reconstruct_xet_staging_parallel(
        plan,
        staging,
        cache,
        Provenance::Public,
        fetch_range,
        |written| {
            cancellation.set_received(written);
            if cancellation.is_cancelled() {
                return Err(io::Error::new(io::ErrorKind::Interrupted, "Xet paused"));
            }
            Ok(())
        },
    );
    finish_xet_staging(staging, report)
}

fn finish_xet_staging(
    staging: &Path,
    report: Result<fetchpath_providers::XetTransferReport, XetError>,
) -> Result<Option<(u64, String)>, DownloadError> {
    let retained = || staging.exists().then(|| staging.to_path_buf());
    match report {
        Ok(report) => Ok(Some((report.total_bytes, report.observed_sha256))),
        Err(XetError::FileDigestMismatch { expected, observed }) => {
            Err(DownloadError::ChecksumMismatch {
                expected,
                observed,
                published: None,
                staging: retained(),
            })
        }
        Err(XetError::FileHashMismatch { expected, observed }) => {
            Err(DownloadError::SecurityRejected {
                code: "integrity.checksum_mismatch",
                detail: format!(
                    "reconstructed Xet file expected xet hash {expected}, received {observed}"
                ),
                staging: retained(),
            })
        }
        Err(_) => Ok(None),
    }
}

fn fetch_range(
    request: &DownloadRequest,
    url: &str,
    start: u64,
    end: u64,
) -> Result<Vec<u8>, String> {
    if !url.starts_with("https://") || request.cancellation.is_cancelled() {
        return Err("Xet range unavailable".into());
    }
    let length = end
        .checked_sub(start)
        .and_then(|d| d.checked_add(1))
        .filter(|&len| len <= fetchpath_providers::MAX_XORB_FETCH_BYTES)
        .ok_or_else(|| "Xet range invalid or exceeds fetch limit".to_owned())?;
    let expected_len =
        usize::try_from(length).map_err(|_| "Xet range length overflow".to_owned())?;
    let mut status = 0;
    let mut body = Vec::with_capacity(expected_len);
    let cancelled = || request.cancellation.is_cancelled();
    let timeout = request.pacer.as_ref().map_or(30, |pacer| {
        let (global, job) = pacer.configured_rates();
        [global, job]
            .into_iter()
            .filter(|rate| *rate > 0)
            .min()
            .map_or(30, |rate| 30 + length.div_ceil(rate))
    });
    fetch_single_request(
        url,
        &Default::default(),
        64 * 1024,
        Some((start, length)),
        Duration::from_secs(timeout),
        |header| {
            if let Some(line) = header.strip_prefix(b"HTTP/")
                && let Ok(line) = std::str::from_utf8(line)
            {
                status = line
                    .split_ascii_whitespace()
                    .nth(1)
                    .and_then(|code| code.parse().ok())
                    .unwrap_or(0);
            }
        },
        |bytes| {
            if let Some(pacer) = &request.pacer {
                pacer.consume(bytes.len(), &cancelled);
            }
            if cancelled() || body.len() + bytes.len() > length as usize {
                return Err(io::Error::other("Xet range interrupted or oversized"));
            }
            body.extend_from_slice(bytes);
            Ok(())
        },
        cancelled,
    )
    .map_err(|_| "Xet range unavailable".to_string())?;
    if status != 206 || body.len() != length as usize {
        return Err("Xet range response has the wrong status or length".into());
    }
    Ok(body)
}
