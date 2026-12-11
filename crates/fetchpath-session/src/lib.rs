//! The download session: the queue, its persistence, scheduling, retry
//! policy, rate estimates, history, settings, media orchestration, agent
//! policy, and public sharing.
//!
//! Hosted solely by the headless engine (`fetchpath engine`). Holds no UI or
//! transport types; every client reaches it through `fetchpath-protocol`.

pub use fetchpath_browser_inbox as browser_inbox;
pub use fetchpath_core::{
    Authentication, CompatibilityCapabilities, CompatibilityContext, CompatibilityProtocol,
    CredentialSecret,
};
mod access;
mod compat_store;
mod durable;
pub mod engine;
pub mod lan;
mod persist;
pub mod policy;
mod provenance;
mod rate;
mod reconcile;
mod record;
pub mod rules;
pub mod settings;
pub mod share;
pub mod space;
mod submit;
mod types;
mod validation;
mod wire;
mod xet;

pub(crate) use record::{error_code, failure_code};
pub use types::{
    APPROVAL_EXPIRY_MS, CancelResponse, JobDetails, JobDraft, JobSnapshot, MAX_CACHE_QUOTA_BYTES,
    MIN_CACHE_QUOTA_BYTES, MediaDraft, MultiSourceDraft, MultiSourceSpec, PersistedMirror,
    QueueStats, TorrentDraft, TorrentPolicy,
};
pub(crate) use types::{Origin, PublishedOutput, SegmentView};
pub(crate) use validation::plain_path;

use browser_inbox::BridgeStore;
#[cfg(test)]
use durable::RecordDurable;
use durable::{Durable, RemovedJob};
use fetchpath_core::{
    BandwidthPacer, ConnectionPartition, ConnectionPool, PoolKey, RequestContext, TokenBucket,
    normalize_sha256,
};
use fetchpath_media::{MediaInspection, MediaJob, MediaTools};
use fetchpath_protocol::model::JobPriority;
use fetchpath_protocol::principal::{AgentName, AgentPolicy, ApprovalReason, Principal};
#[cfg(all(test, windows))]
use fetchpath_torrent::JobState as TorrentJobState;
#[cfg(test)]
use persist::{ENGINE_FILE, PersistedQueue, PersistedRecord, load_persisted, save_persisted};
use persist::{Loaded, newer_queue_explanation, write_json_atomically};
#[cfg(test)]
use rate::RateEstimate;
use record::{
    JobHandle, QueueRecord, UNREADABLE_CHECKSUM, checked_checksum, discover_media_tools,
    file_job_for_record, find_record, find_record_mut, has_checksum, is_terminal, now_ms,
    refresh_record, remaining_bytes, retried_automatically, sample_rate, show_waiting_for_space,
    torrent_job,
};
#[cfg(test)]
use record::{action_for_error, recovery_action};
use settings::Settings;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;
#[cfg(test)]
use validation::published_inside;
use validation::{
    display_url, is_media_page, redact_userinfo, restartable_url, torrent_metadata_path,
    unique_browser_destination, validated_compatibility_source, validated_destination,
    validated_source, validated_torrent_destination, validated_torrent_source,
};

const QUEUE_SCHEMA_VERSION: u32 = 2;
const ENGINE_SCHEMA_VERSION: u32 = 1;
const MAX_TORRENT_METADATA_BYTES: u64 = 4 * 1024 * 1024;
pub const DEFAULT_MAX_ACTIVE: usize = 3;
/// Upper bound for an inter-process address. Long enough for real signed links,
/// short enough that a malformed renderer message cannot force unbounded work.
const MAX_SOURCE_LENGTH: usize = 8_192;
/// Upper bound for a destination path. Windows long paths stop well below this.
pub const MAX_DESTINATION_LENGTH: usize = 4_096;
const MAX_UNBOUND_COMPATIBILITY_CREDENTIALS: usize = 32;

type ProvenanceWorker = (OutputIdentity, std::thread::JoinHandle<(bool, bool)>);

#[derive(Clone)]
struct OutputIdentity {
    destination: PathBuf,
    job_revision: u64,
    observed_sha256: Option<String>,
}

impl OutputIdentity {
    fn of(record: &QueueRecord) -> Self {
        Self {
            destination: record.destination.clone(),
            job_revision: record.durable.job_revision,
            observed_sha256: record.view.observed_sha256.clone(),
        }
    }

    fn matches(&self, record: &QueueRecord) -> bool {
        record.view.state == "completed"
            && self.destination == record.destination
            && self.job_revision == record.durable.job_revision
            && self.observed_sha256 == record.view.observed_sha256
    }
}

/// A retry time holds only while the record still waits for it. Any other
/// record drops it, whether or not automatic retry is on, so an attempt
/// that started (and maybe failed) never reads as retrying again.
fn drop_stale_retry_times(records: &mut [QueueRecord], now: u64) {
    for record in records {
        let waiting =
            record.view.state == "scheduled" && record.retry_at_ms.is_some_and(|due| due > now);
        if !waiting {
            record.retry_at_ms = None;
        }
    }
}

fn needs_output_marker(record: &QueueRecord) -> bool {
    record.view.state == "completed"
        && !record.provenance_marked
        && (!record.public_origin
            || record
                .restart_url
                .as_deref()
                .is_some_and(policy::has_userinfo))
}

enum ReadOnlyQueue {
    Newer(String),
    Corrupt,
}

impl ReadOnlyQueue {
    fn message(&self) -> &str {
        match self {
            Self::Newer(message) => message,
            Self::Corrupt => {
                "The SQLite download list is damaged and Fetchpath has paused the queue. \
                Keep queue-v1.sqlite3 and its WAL together for recovery or restore them from a known-good backup before restarting."
            }
        }
    }
}

pub struct Session {
    inner: Mutex<QueueState>,
    /// Coalesced wakeups for commands and settled transfers. No queue or
    /// durable locks are taken by a worker's completion callback.
    wake: Arc<ReconcileWake>,
    state_path: Option<PathBuf>,
    /// Hashes of credentialed outputs (contract D8, FP-121). Locked after
    /// `inner`, never before it.
    provenance: Arc<Mutex<provenance::Provenance>>,
    provenance_work: Mutex<HashMap<String, ProvenanceWorker>>,
    directory_work: Mutex<HashMap<PathBuf, std::thread::JoinHandle<()>>>,
    settings_path: Option<PathBuf>,
    /// Guarded separately from the queue so reading a setting never waits on a
    /// transfer, and so a settings write cannot deadlock against the poll.
    settings: Mutex<Settings>,
    /// True when the stored settings file had to be repaired on load.
    settings_repaired: bool,
    browser_store: Option<BridgeStore>,
    compat_store: compat_store::CompatCredentialStore,
    browser_download_dir: Option<PathBuf>,
    media_tools: Mutex<Option<MediaTools>>,
    /// The ledger, the event log and the subscribers (FP-051). Locked after
    /// `inner`, never before it.
    durable: Mutex<Durable>,
    /// Metadata copies retired by a source change or removal. Delete only
    /// after the queue rename commits, including deferred Engine commands.
    retired_torrent_metadata: Mutex<Vec<PathBuf>>,
    /// Set when the engine stops: no job starts any more (FP-053).
    halted: std::sync::atomic::AtomicBool,
    /// When running downloads' drives were last measured (FP-101).
    space_checked_ms: std::sync::atomic::AtomicU64,
    /// Drive measurements, taken off the queue lock.
    space: Arc<space::SpaceCache>,
    /// Set when the queue was written by a newer Fetchpath (FP-070): the
    /// saved list is shown as it is, nothing starts, and nothing is written
    /// over it. Holds the explanation.
    read_only: Option<ReadOnlyQueue>,
    /// What each configured agent may do without asking (contract D1).
    agents: Mutex<BTreeMap<AgentName, AgentPolicy>>,
    agents_path: Option<PathBuf>,
    /// The content cache, when the host gave one (FP-032). The person's and
    /// the browser's checksum-verified downloads complete from it and fill
    /// it; an agent's never touch it, so an agent cannot learn what the
    /// person has downloaded or obtain it by naming its checksum.
    cache_root: Mutex<Option<PathBuf>>,
    /// Paired devices and sharing, when the host gave a place for them.
    lan: std::sync::OnceLock<lan::Lan>,
    /// Sizes of links looked at lately, so a size rule decides the same way
    /// when the job is created as it did on the card.
    inspected_sizes: Mutex<std::collections::VecDeque<(String, u64)>>,
    /// Engine-wide bandwidth token bucket shared by all running file downloads
    /// (FP-150). Updated live when `max_bytes_per_second` changes in settings.
    global_pacer: Arc<TokenBucket>,
    /// Partitioned engine-wide HTTP connection, DNS, and TLS session pool
    /// keyed by `(principal, Public)` (FP-151). Credentialed jobs never attach.
    http_pool: ConnectionPool,
}

#[derive(Default)]
struct ReconcileWake {
    pending: Mutex<bool>,
    ready: Condvar,
}

impl ReconcileWake {
    fn notify(&self) {
        *self.pending.lock().expect("reconcile wake poisoned") = true;
        self.ready.notify_all();
    }

    fn wait(&self, timeout: Duration) -> bool {
        let pending = self.pending.lock().expect("reconcile wake poisoned");
        let (mut pending, _) = self
            .ready
            .wait_timeout_while(pending, timeout, |pending| !*pending)
            .expect("reconcile wake poisoned");
        std::mem::take(&mut *pending)
    }
}

/// Extracts a normalized lowercase host (without userinfo or port) for per-host
/// queue fairness (FP-150).
fn record_host(record: &QueueRecord) -> Option<String> {
    let url = record.live_url.as_deref().unwrap_or(&record.display_url);
    url_host(url)
}

fn url_host(url: &str) -> Option<String> {
    let (scheme, rest) = url.split_once("://")?;
    // Require a valid RFC 3986 scheme before `://` so non-authority URIs such
    // as `magnet:?xt=...&tr=https://tracker.example/...` never inherit a query
    // parameter's tracker host (FP-150).
    let mut bytes = scheme.bytes();
    let first = bytes.next()?;
    if !first.is_ascii_alphabetic()
        || !bytes.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
    {
        return None;
    }
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    let hostport = authority.rsplit_once('@').map_or(authority, |(_, hp)| hp);
    if hostport.is_empty() {
        return None;
    }
    let host = if let Some(rest) = hostport.strip_prefix('[') {
        rest.split_once(']')?.0
    } else {
        hostport.split_once(':').map_or(hostport, |(h, _)| h)
    };
    (!host.is_empty()).then(|| host.to_ascii_lowercase())
}

/// How many inspected sizes are remembered.
const REMEMBERED_SIZES: usize = 64;

#[derive(Default)]
struct QueueState {
    records: Vec<QueueRecord>,
    /// Registered refs awaiting enqueue or Forget. Startup prunes disk refs
    /// without a committed job, so this set starts empty.
    unbound_compatibility_credentials: HashSet<String>,
    /// Downloads stopped at their checkpoint because their drive reached
    /// the disk reserve (FP-101). They go back to the queue once stopped
    /// and start again when there is room. Not saved: after a restart the
    /// queue simply checks the room again.
    space_stopped: std::collections::HashSet<String>,
    /// Pages captured from the browser that are media rather than files. They
    /// open in Add download, where the quality is chosen, instead of being
    /// saved as a web page. Their captures stay pending in the browser inbox
    /// until a client takes them (FP-056), so an engine that leaves before
    /// any window opens loses none.
    link_reviews: Vec<LinkReview>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct LinkReview {
    capture_id: String,
    credential_ref: String,
    url: String,
}

impl Session {
    #[cfg(test)]
    fn load(state_path: PathBuf, max_active: usize) -> io::Result<Self> {
        Self::load_with_browser(state_path, max_active, None)
    }

    pub fn load_with_browser(
        state_path: PathBuf,
        max_active: usize,
        browser_download_dir: Option<PathBuf>,
    ) -> io::Result<Self> {
        let (loaded_queue, loaded_engine, store) = persist::open_store(&state_path)?;
        let (persisted, displayed, read_only) = match loaded_queue {
            Loaded::Current(queue) => (Some(queue), None, None),
            Loaded::Newer { version, queue } => (
                None,
                queue,
                Some(ReadOnlyQueue::Newer(newer_queue_explanation(version))),
            ),
            Loaded::Corrupt => (None, None, Some(ReadOnlyQueue::Corrupt)),
            Loaded::Missing => (None, None, None),
        };
        let (generation, cursor) = persisted.as_ref().map_or((0, 0), |queue| {
            (queue.engine_generation, queue.engine_cursor)
        });
        let (engine, discarded, seen) = loaded_engine.committed(generation, cursor);
        let now = now_ms();
        let browser_store = state_path
            .parent()
            .map(|parent| BridgeStore::new(parent.to_path_buf()));
        let compat_store = compat_store::CompatCredentialStore::for_state_path(Some(&state_path));
        let settings_path = state_path.with_file_name("settings-v1.json");
        let agents_path = state_path.with_file_name(policy::AGENTS_FILE);
        let loaded = settings::load(&settings_path);
        let mut stored = loaded.settings;
        // A caller-supplied concurrency (the tests, and the launch default) only
        // applies when the user has never chosen one themselves.
        if !settings_path.exists() {
            stored.max_active_downloads = max_active;
            stored.clamp();
        }
        let media_tools = discover_media_tools(stored.media_tools_dir.as_deref());
        let records: Vec<QueueRecord> = persisted
            .map(|queue| {
                queue
                    .records
                    .into_iter()
                    .map(|saved| {
                        QueueRecord::restore(
                            saved,
                            now,
                            browser_store.as_ref(),
                            Some(&compat_store),
                            media_tools.as_ref(),
                            &state_path,
                        )
                    })
                    .collect()
            })
            .unwrap_or_default();
        // Show newer rows as saved, without preparing jobs or opening secrets.
        let mut records = displayed.map_or(records, |queue| {
            queue.records.into_iter().map(QueueRecord::shown).collect()
        });
        if read_only.is_none() {
            let bound = records
                .iter()
                .filter_map(|record| record.credential_ref.as_deref())
                .collect();
            compat_store.prune_unbound(&bound);
        }
        for record in &mut records {
            seen.advance(record);
        }
        let global_pacer = Arc::new(TokenBucket::new(stored.max_bytes_per_second));
        Ok(Self {
            wake: Arc::default(),
            inner: Mutex::new(QueueState {
                records,
                ..QueueState::default()
            }),
            provenance: Arc::new(Mutex::new(provenance::Provenance::load(
                state_path.parent(),
            ))),
            provenance_work: Mutex::default(),
            directory_work: Mutex::default(),
            state_path: Some(state_path),
            settings_path: Some(settings_path),
            settings: Mutex::new(stored),
            settings_repaired: loaded.repaired,
            browser_store,
            compat_store,
            browser_download_dir,
            media_tools: Mutex::new(media_tools),
            durable: Mutex::new(Durable {
                store,
                engine,
                // Rewrite the engine file once without what never committed.
                engine_changed: discarded,
                committed: generation,
                ..Durable::default()
            }),
            retired_torrent_metadata: Mutex::new(Vec::new()),
            halted: std::sync::atomic::AtomicBool::new(read_only.is_some()),
            space_checked_ms: std::sync::atomic::AtomicU64::new(0),
            space: space::SpaceCache::new(space::probe),
            read_only,
            agents: Mutex::new(policy::AgentsFile::load(&agents_path)),
            agents_path: Some(agents_path),
            cache_root: Mutex::default(),
            lan: std::sync::OnceLock::new(),
            inspected_sizes: Mutex::default(),
            global_pacer,
            http_pool: ConnectionPool::new(),
        })
    }

    #[cfg(test)]
    fn in_memory(max_active: usize) -> Self {
        let mut stored = Settings {
            max_active_downloads: max_active,
            // Tiny fixtures must not depend on the host drive's free-space ratio.
            disk_reserve_bytes: 1,
            ..Settings::default()
        };
        stored.clamp();
        let global_pacer = Arc::new(TokenBucket::new(stored.max_bytes_per_second));
        Self {
            wake: Arc::default(),
            inner: Mutex::new(QueueState::default()),
            provenance: Arc::default(),
            provenance_work: Mutex::default(),
            directory_work: Mutex::default(),
            state_path: None,
            settings_path: None,
            settings: Mutex::new(stored),
            settings_repaired: false,
            browser_store: None,
            compat_store: compat_store::CompatCredentialStore::for_state_path(None),
            browser_download_dir: None,
            media_tools: Mutex::new(None),
            durable: Mutex::new(Durable::default()),
            retired_torrent_metadata: Mutex::new(Vec::new()),
            halted: std::sync::atomic::AtomicBool::new(false),
            space_checked_ms: std::sync::atomic::AtomicU64::new(0),
            space: space::SpaceCache::new(space::probe),
            read_only: None,
            agents: Mutex::new(BTreeMap::new()),
            agents_path: None,
            cache_root: Mutex::default(),
            lan: std::sync::OnceLock::new(),
            inspected_sizes: Mutex::default(),
            global_pacer,
            http_pool: ConnectionPool::new(),
        }
    }

    #[cfg(all(test, windows))]
    fn in_memory_with_media(max_active: usize, media_tools: MediaTools) -> Self {
        let jobs = Self::in_memory(max_active);
        *jobs.media_tools.lock().expect("media tools poisoned") = Some(media_tools);
        jobs
    }

    pub fn settings(&self) -> Settings {
        self.settings.lock().expect("settings poisoned").clone()
    }

    /// Whether the engine is kept running in the background (FP-101).
    pub fn hub_mode(&self) -> bool {
        self.settings.lock().expect("settings poisoned").hub_mode
    }

    /// Downloads transferring now, as opposed to queued or scheduled.
    pub fn running_count(&self) -> usize {
        if self.read_only.is_some() {
            return 0;
        }
        // Read as it stands: reconciling belongs to the engine's own pass.
        let state = self.inner.lock().expect("desktop jobs poisoned");
        state
            .records
            .iter()
            .filter(|record| record.view.state == "running")
            .count()
    }

    /// The name clients show for this engine (contract D6).
    pub fn instance_name(&self) -> String {
        self.settings
            .lock()
            .expect("settings poisoned")
            .display_instance_name()
    }

    /// True when the stored settings file was unusable on load and defaults
    /// were substituted.
    pub fn settings_repaired(&self) -> bool {
        self.settings_repaired
    }

    /// Why the queue cannot be changed, when it was written by a newer
    /// Fetchpath (FP-070).
    pub fn read_only(&self) -> Option<&str> {
        self.read_only.as_ref().map(ReadOnlyQueue::message)
    }

    /// Media pages sent from the browser, each handed out once. Only now is
    /// the capture marked done and its protected context, which a media page
    /// does not use, deleted. Both happen under the queue lock, so the next
    /// intake cannot offer the page again.
    pub fn take_link_reviews(&self) -> Vec<String> {
        let mut state = self.inner.lock().expect("desktop jobs poisoned");
        let reviews = std::mem::take(&mut state.link_reviews);
        let mut urls = Vec::with_capacity(reviews.len());
        for review in reviews {
            if let Some(store) = self.browser_store.as_ref() {
                // A receipt that cannot be written offers the page again
                // after a restart, which is the safe way round.
                let _ = store.mark_processed(&review.capture_id, "link-review");
                let _ = store.remove_secret(&review.credential_ref);
            }
            if !urls.contains(&review.url) {
                urls.push(review.url);
            }
        }
        urls
    }

    fn max_active(&self) -> usize {
        self.settings().max_active_downloads
    }

    fn media_tools(&self) -> Option<MediaTools> {
        self.media_tools
            .lock()
            .expect("media tools poisoned")
            .clone()
    }

    /// Keeps the content cache at `root`. Without this call nothing is cached.
    pub fn use_cache(&self, root: PathBuf) {
        *self.cache_root.lock().expect("cache poisoned") = Some(root);
    }

    /// Resolves a model or dataset repository link to one commit and its
    /// files (FP-022). Nothing is queued.
    pub fn inspect_repository(
        &self,
        link: &str,
    ) -> Result<fetchpath_protocol::model::RepositoryView, String> {
        let reference = fetchpath_providers::parse(link).ok_or_else(|| {
            "That is not a Hugging Face repository link, such as hf://owner/name or https://huggingface.co/owner/name.".to_string()
        })?;
        let listing =
            fetchpath_providers::resolve(&reference).map_err(|error| error.to_string())?;
        Ok(fetchpath_protocol::model::RepositoryView {
            provider: "huggingface".into(),
            kind: listing.kind.name().into(),
            total_bytes: listing.files.iter().filter_map(|file| file.size).sum(),
            files: listing
                .files
                .into_iter()
                .map(|file| fetchpath_protocol::model::RepositoryFile {
                    path: file.path,
                    size: file.size,
                    sha256: file.sha256,
                    url: file.url,
                })
                .collect(),
            repo: listing.repo,
            revision: listing.revision,
            commit: listing.commit,
            skipped: listing.skipped,
        })
    }

    /// Reconstructs a public Hugging Face Xet file into `destination` using
    /// verified chunk reuse from this session's `ContentCache` (FP-155).
    pub fn materialize_xet_file(
        &self,
        plan: &fetchpath_providers::XetReconstruction,
        destination: &str,
    ) -> Result<fetchpath_providers::XetTransferReport, String> {
        let destination = validated_destination(destination)?;
        let mut cache = self.open_cache()?;
        fetchpath_providers::reconstruct_xet_file_http(
            plan,
            &destination,
            &mut cache,
            fetchpath_core::fetchpath_cache::Provenance::Public,
        )
        .map_err(|error| error.to_string())
    }

    /// Keeps paired devices and the sharing switch in `dir`, sharing from
    /// the cache at `cache_root`, and resumes sharing if it was left on.
    pub fn use_lan(&self, dir: PathBuf, cache_root: PathBuf) {
        if self.lan.set(lan::Lan::new(dir, cache_root)).is_ok() {
            self.lan().expect("just set").resume();
        }
    }

    pub fn lan(&self) -> Result<&lan::Lan, String> {
        self.lan
            .get()
            .ok_or_else(|| "Paired devices are not available in this Fetchpath.".to_string())
    }

    fn cache_config(settings: &Settings) -> fetchpath_core::fetchpath_cache::CacheConfig {
        let quota = settings.cache_quota_bytes;
        fetchpath_core::fetchpath_cache::CacheConfig::new(quota, quota)
    }

    fn open_cache(&self) -> Result<fetchpath_core::fetchpath_cache::ContentCache, String> {
        let root = self
            .cache_root
            .lock()
            .expect("cache poisoned")
            .clone()
            .ok_or_else(|| "This Fetchpath keeps no cache.".to_string())?;
        fetchpath_core::fetchpath_cache::ContentCache::open(
            &root,
            Self::cache_config(&self.settings()),
        )
        .map_err(|error| format!("The cache cannot be read: {error}"))
    }

    /// How much the cache holds, and its bounds.
    pub fn cache_status(&self) -> Result<fetchpath_protocol::model::CacheView, String> {
        let cache = self.open_cache()?;
        Ok(fetchpath_protocol::model::CacheView {
            bytes: cache.total_bytes(),
            entries: cache.entries().len() as u64,
            quota_bytes: cache.config().quota_bytes,
            min_quota_bytes: MIN_CACHE_QUOTA_BYTES,
            max_quota_bytes: MAX_CACHE_QUOTA_BYTES,
        })
    }

    /// Empties the cache. Saved downloads are separate files and stay.
    pub fn clear_cache(&self) -> Result<fetchpath_protocol::model::CacheView, String> {
        self.open_cache()?
            .clear()
            .map_err(|error| format!("The cache could not be cleared: {error}"))?;
        self.cache_status()
    }

    fn media_tools_install_dir(&self) -> Result<PathBuf, String> {
        self.data_dir()
            .map(|dir| dir.join("media-tools"))
            .ok_or_else(|| "This session has no data folder for media tools.".to_owned())
    }

    fn map_tools_status(
        status: fetchpath_media::setup::ToolsStatus,
    ) -> fetchpath_protocol::model::MediaToolsStatus {
        fetchpath_protocol::model::MediaToolsStatus {
            ready: status.ready,
            yt_dlp_path: status.yt_dlp_path,
            ffmpeg_dir: status.ffmpeg_dir,
            yt_dlp_version: status.yt_dlp_version,
            ffmpeg_version: status.ffmpeg_version,
            js_runtime_name: status.js_runtime_name,
            js_runtime_path: status.js_runtime_path,
            js_runtime_version: status.js_runtime_version,
            install_dir: status.install_dir,
            available: status
                .available
                .into_iter()
                .map(|tool| fetchpath_protocol::model::AvailableTool {
                    name: tool.name,
                    version: tool.version,
                    url: tool.url,
                    checksum_source: tool.checksum_source,
                    license: tool.license,
                    pinned: tool.pinned,
                })
                .collect(),
            problem: status.problem,
        }
    }

    /// Readiness and install location of `yt-dlp` and `ffmpeg`.
    pub fn media_tools_status(
        &self,
    ) -> Result<fetchpath_protocol::model::MediaToolsStatus, String> {
        let install_dir = self.media_tools_install_dir()?;
        let configured = self.settings().media_tools_dir;
        Ok(Self::map_tools_status(fetchpath_media::setup::status(
            configured.as_deref(),
            &install_dir,
        )))
    }

    /// Downloads and verifies the pinned media helpers into the engine's data
    /// folder, saves the folder in settings, and returns the updated status.
    pub fn install_media_tools(
        &self,
    ) -> Result<fetchpath_protocol::model::MediaToolsStatus, String> {
        let install_dir = self.media_tools_install_dir()?;
        fetchpath_media::setup::install(&install_dir)?;
        let mut next = self.settings();
        next.media_tools_dir = Some(install_dir.display().to_string());
        self.update_settings(next)?;
        self.media_tools_status()
    }

    /// Validates a user-chosen folder holding `yt-dlp` and `ffmpeg`, saves it
    /// in settings, and returns the updated status.
    pub fn use_media_tools_dir(
        &self,
        directory: &str,
    ) -> Result<fetchpath_protocol::model::MediaToolsStatus, String> {
        if directory.len() > MAX_DESTINATION_LENGTH {
            return Err("That folder path is too long.".into());
        }
        let accepted = fetchpath_media::setup::use_directory(&PathBuf::from(directory))?;
        let mut next = self.settings();
        next.media_tools_dir = Some(accepted);
        self.update_settings(next)?;
        self.media_tools_status()
    }

    /// Applies a settings change, clamping it first and re-resolving anything
    /// the change affects.
    pub fn update_settings(&self, mut next: Settings) -> Result<Settings, String> {
        next.clamp();
        let tools_dir_changed = {
            let current = self.settings.lock().expect("settings poisoned");
            current.media_tools_dir != next.media_tools_dir
        };
        if tools_dir_changed {
            *self.media_tools.lock().expect("media tools poisoned") =
                discover_media_tools(next.media_tools_dir.as_deref());
        }
        let quota_lowered = next.cache_quota_bytes < self.settings().cache_quota_bytes;
        *self.settings.lock().expect("settings poisoned") = next.clone();
        self.global_pacer.set_rate(next.max_bytes_per_second);
        if quota_lowered && let Ok(mut cache) = self.open_cache() {
            let _ = cache.trim();
        }
        if let Some(path) = self.settings_path.as_ref() {
            settings::save(path, &next).map_err(|error| {
                format!("Could not save settings at {}: {error}", path.display())
            })?;
        }
        // A higher concurrency takes effect immediately rather than at the next
        // poll, so raising the limit visibly starts the next waiting download.
        let mut state = self.inner.lock().expect("desktop jobs poisoned");
        self.reconcile_locked(&mut state);
        let _ = self.save_locked(&mut state);
        Ok(next)
    }

    pub fn list(&self) -> Result<Vec<JobSnapshot>, String> {
        let mut state = self.inner.lock().expect("desktop jobs poisoned");
        let processed = self.ingest_browser_locked(&mut state)?;
        self.reconcile_locked(&mut state);
        self.save_locked(&mut state)?;
        let snapshots = state
            .records
            .iter()
            .rev()
            .map(|record| record.view.clone())
            .collect();
        drop(state);
        if let Some(store) = self.browser_store.as_ref() {
            for (capture_id, job_id) in processed {
                store
                    .mark_processed(&capture_id, &job_id)
                    .map_err(|error| format!("Browser capture was queued but its receipt could not be updated: {error}"))?;
            }
        }
        Ok(snapshots)
    }

    pub fn snapshot(&self, job_id: &str) -> Result<JobSnapshot, String> {
        self.list()?
            .into_iter()
            .find(|job| job.job_id == job_id)
            .ok_or_else(|| "This download is no longer available.".to_string())
    }

    pub fn details(&self, job_id: &str) -> Result<JobDetails, String> {
        let mut state = self.inner.lock().expect("desktop jobs poisoned");
        self.reconcile_locked(&mut state);
        let record = find_record(&state, job_id)?;
        // Only a running file download has ranges in flight; media reports none.
        let segments = match (&record.job, record.view.state.as_str()) {
            (Some(JobHandle::File(job)), "running") => job
                .segments()
                .into_iter()
                .map(|segment| SegmentView {
                    start: segment.start,
                    end: segment.end,
                    received: segment.received,
                })
                .collect(),
            _ => Vec::new(),
        };
        Ok(JobDetails {
            job: record.view.clone(),
            segments,
        })
    }

    pub fn cancel(&self, job_id: &str) -> Result<CancelResponse, String> {
        let mut state = self.inner.lock().expect("desktop jobs poisoned");
        self.reconcile_locked(&mut state);
        // Cancelled while stopping at the disk reserve: it is not queued
        // again; it reads as what its worker reports.
        let stopping = state.space_stopped.remove(job_id);
        let record = find_record_mut(&mut state, job_id)?;
        // Its worker was already taken to be joined (or it was requeued
        // without one), so there is nothing to cancel but the wait itself:
        // end it here, or the requeue would start the file again.
        let held_for_space = record.job.is_none()
            && record.view.state == "queued"
            && (stopping || record.view.waiting_for_space);
        if stopping {
            record.view.waiting_for_space = false;
            refresh_record(record);
        }
        if held_for_space {
            record.view.waiting_for_space = false;
            record.view.state = "cancelled".into();
            record.view.error = None;
            record.view.action = None;
            record.view.retryable = false;
            record.finished_at_ms = Some(now_ms());
            record.view.finished_at_ms = record.finished_at_ms;
        }
        // Cancelling a job that waits for approval ends it; the person no
        // longer has anything to decide.
        let awaiting = record.awaiting_approval();
        if awaiting {
            if let Some(approval) = record.approval.as_mut() {
                approval.withdrawn = true;
            }
            if record.job.is_none() {
                record.view.state = "cancelled".into();
                record.finished_at_ms = Some(now_ms());
                record.view.finished_at_ms = record.finished_at_ms;
            }
        }
        let was_paused = record.view.state == "paused";
        if was_paused {
            record.view.state = "cancelled".into();
            record.view.error = None;
            record.view.action = None;
            record.view.retryable = false;
            record.finished_at_ms = Some(now_ms());
            record.view.finished_at_ms = record.finished_at_ms;
        }
        let outcome = if let Some(job) = record.job.as_ref() {
            match job.cancel_removing_staging() {
                // A size stop already cancelled it; this cancel is the one
                // that counts.
                "already_terminal" if awaiting || was_paused => "accepted",
                outcome => outcome,
            }
        } else if awaiting || held_for_space || was_paused {
            "accepted"
        } else {
            "already_terminal"
        };
        refresh_record(record);
        // Clean up retained staging/checkpoint files for inactive (e.g. paused,
        // queued, or already-stopped) file jobs when no other non-terminal job
        // targets the same destination. Running jobs clean up their own staging
        // after worker I/O quiesces via `cancel_removing_staging()`.
        // Only a job that has actually ended cancelled loses its partial data:
        // a `needs_source` or retryable `failed` job keeps what it has.
        let cleanup_destination = if outcome != "too_late"
            && record.view.state == "cancelled"
            && record.view.kind == "file"
        {
            Some(record.destination.clone())
        } else {
            None
        };
        if let Some(destination) = cleanup_destination {
            // A retryable `failed` or `needs_source` sibling still owns resumable
            // staging under this destination, so only cancelled or completed
            // siblings let the scan run.
            let shared_active = state.records.iter().any(|other| {
                other.id != job_id
                    && other.destination == destination
                    && !matches!(other.view.state.as_str(), "cancelled" | "completed")
            });
            if !shared_active
                && fetchpath_core::remove_staging_for_destination(&destination).is_err()
                && let Some(record) = state.records.iter_mut().find(|r| r.id == job_id)
            {
                record.view.cleanup_pending = true;
            }
        }
        self.save_locked(&mut state)?;
        Ok(CancelResponse {
            outcome,
            job: find_record(&state, job_id)?.view.clone(),
        })
    }

    pub fn start_now(&self, job_id: &str) -> Result<JobSnapshot, String> {
        let mut state = self.inner.lock().expect("desktop jobs poisoned");
        let record = find_record_mut(&mut state, job_id)?;
        if record.view.state != "scheduled" && record.view.state != "queued" {
            return Err("Only queued or scheduled downloads can start now.".into());
        }
        record.not_before_ms = None;
        record.view.not_before_ms = None;
        record.view.state = "queued".into();
        self.reconcile_locked(&mut state);
        self.save_locked(&mut state)?;
        Ok(find_record(&state, job_id)?.view.clone())
    }

    /// Moves a queued or scheduled download to a new start time.
    pub fn reschedule(&self, job_id: &str, not_before_ms: u64) -> Result<JobSnapshot, String> {
        let mut state = self.inner.lock().expect("desktop jobs poisoned");
        let record = find_record_mut(&mut state, job_id)?;
        if record.view.state != "scheduled" && record.view.state != "queued" {
            return Err("Only queued or scheduled downloads can be rescheduled.".into());
        }
        record.not_before_ms = Some(not_before_ms);
        record.view.not_before_ms = Some(not_before_ms);
        record.view.state = if not_before_ms > now_ms() {
            "scheduled".into()
        } else {
            "queued".into()
        };
        self.reconcile_locked(&mut state);
        self.save_locked(&mut state)?;
        Ok(find_record(&state, job_id)?.view.clone())
    }

    /// Returns a job's currently configured per-job bandwidth cap, if any.
    pub(crate) fn job_bandwidth_limit(&self, job_id: &str) -> Option<u64> {
        let state = self.inner.lock().expect("desktop jobs poisoned");
        find_record(&state, job_id)
            .ok()
            .and_then(|record| record.max_bytes_per_second)
    }

    /// Returns the shared `(principal, Public)` HTTP connection/DNS/TLS pool
    /// partition for `record`, or `None` for any credentialed or proxied job
    /// so credentialed transfers never share connections or TLS tickets (FP-151).
    fn pool_for_record(&self, record: &QueueRecord) -> Option<Arc<ConnectionPartition>> {
        if !record.public_origin
            || record.credential_ref.is_some()
            || !record.live_context.is_credential_free()
            || record.live_context.has_proxy()
            || record.live_url.as_deref().is_some_and(policy::has_userinfo)
        {
            return None;
        }
        self.http_pool
            .partition(PoolKey::public(record.principal.to_string()))
            .ok()
    }

    /// Applies mutable policy fields (`schedule`, `priority`, and/or
    /// `max_bytes_per_second`) atomically (FP-150).
    ///
    /// `schedule`:
    /// - `None` leaves schedule unchanged
    /// - `Some(None)` starts now (clears `not_before_ms`)
    /// - `Some(Some(ms))` reschedules to `ms`
    ///
    /// `max_bytes_per_second`:
    /// - `None` leaves per-job bandwidth cap unchanged
    /// - `Some(0)` removes the per-job cap (global ceiling still applies)
    /// - `Some(rate)` sets a clamped per-job ceiling and updates the live
    ///   token bucket immediately for running jobs
    pub fn update_policy(
        &self,
        job_id: &str,
        schedule: Option<Option<u64>>,
        priority: Option<JobPriority>,
        max_bytes_per_second: Option<u64>,
    ) -> Result<JobSnapshot, String> {
        let mut state = self.inner.lock().expect("desktop jobs poisoned");
        let record = find_record_mut(&mut state, job_id)?;
        if is_terminal(&record.view.state) {
            return Err("Completed, cancelled or failed downloads cannot change policy.".into());
        }
        if let Some(sched) = schedule {
            if record.view.state != "scheduled" && record.view.state != "queued" {
                return Err(match sched {
                    None => "Only queued or scheduled downloads can start now.".into(),
                    Some(_) => "Only queued or scheduled downloads can be rescheduled.".into(),
                });
            }
            match sched {
                None => {
                    record.not_before_ms = None;
                    record.view.not_before_ms = None;
                    record.view.state = "queued".into();
                }
                Some(not_before_ms) => {
                    record.not_before_ms = Some(not_before_ms);
                    record.view.not_before_ms = Some(not_before_ms);
                    record.view.state = if not_before_ms > now_ms() {
                        "scheduled".into()
                    } else {
                        "queued".into()
                    };
                }
            }
        }
        if let Some(next_priority) = priority
            && next_priority != JobPriority::Unknown
        {
            record.priority = next_priority;
            record.view.priority = (!next_priority.is_normal()).then_some(next_priority);
        }
        if let Some(limit) = max_bytes_per_second {
            let normalized = if limit == 0 {
                None
            } else {
                Some(limit.max(settings::MIN_BANDWIDTH_BYTES_PER_SECOND))
            };
            record.max_bytes_per_second = normalized;
            record.view.max_bytes_per_second = normalized;
            record.job_pacer.set_rate(normalized.unwrap_or(0));
        }
        self.reconcile_locked(&mut state);
        self.save_locked(&mut state)?;
        Ok(find_record(&state, job_id)?.view.clone())
    }

    pub fn retry(
        &self,
        job_id: &str,
        url: Option<String>,
        destination: Option<String>,
        checksum: Option<String>,
    ) -> Result<JobSnapshot, String> {
        self.retry_as(
            job_id,
            url,
            destination,
            checksum,
            &Principal::User,
            Vec::new(),
        )
    }

    /// Retries on behalf of `by`. Only the person may retry a download they
    /// declined; `hold` puts the retried job back in front of them.
    pub(crate) fn retry_as(
        &self,
        job_id: &str,
        url: Option<String>,
        destination: Option<String>,
        checksum: Option<String>,
        by: &Principal,
        hold: Vec<ApprovalReason>,
    ) -> Result<JobSnapshot, String> {
        let checksum = checksum.map(|text| checked_checksum(&text)).transpose()?;
        let mut state = self.inner.lock().expect("desktop jobs poisoned");
        let record = find_record_mut(&mut state, job_id)?;
        if record.awaiting_approval() {
            return Err("This download is waiting for the person to approve it.".into());
        }
        // Nothing about the approval changes until every check below has
        // passed, so a refused retry cannot shed a hold.
        let mut hold = hold;
        if let Some(approval) = record.approval.as_ref() {
            // A browser could be driven by an agent, so it never reopens a
            // request the person declined or left undecided (FP-104).
            if by.device().is_some() && (approval.denied || approval.withdrawn || approval.expired)
            {
                return Err(
                    "Retry this download in Fetchpath on this PC: it waited for approval.".into(),
                );
            }
            if approval.denied && !by.is_user() {
                return Err("The person declined this download.".into());
            }
            // An agent retrying what it withdrew, or what nobody decided on
            // in time, asks the person again.
            if (approval.withdrawn || approval.expired) && !by.is_user() {
                for reason in &approval.reasons {
                    if !hold.contains(reason) {
                        hold.push(*reason);
                    }
                }
            }
        }
        let url = url
            .map(|url| {
                if record.torrent_policy.is_some() {
                    validated_torrent_source(&url)
                } else {
                    validated_source(&url)
                }
            })
            .transpose()?;
        if url.is_some()
            && !by.is_user()
            && let Some(policy) = record.torrent_policy
        {
            let access = match by {
                Principal::Agent(agent) => Some(self.agent_policy(agent)),
                _ => None,
            };
            let lifts_discovery = access.as_ref().is_some_and(AgentPolicy::lifts_limits);
            let lifts_upload = access.as_ref().is_some_and(AgentPolicy::is_full_access);
            if policy.discover_peers
                && !lifts_discovery
                && !hold.contains(&ApprovalReason::PeerDiscovery)
            {
                hold.push(ApprovalReason::PeerDiscovery);
            }
            if policy.upload && !lifts_upload && !hold.contains(&ApprovalReason::PeerUpload) {
                hold.push(ApprovalReason::PeerUpload);
            }
        }
        let destination = destination
            .map(|destination| validated_destination(&destination))
            .transpose()?;
        if url.is_some() && !by.is_user() {
            // A size approval was for the link the person saw. Dropped even
            // if the retry fails later, which only tightens the limit.
            record.size_approved = false;
        }
        if !matches!(
            record.view.state.as_str(),
            "failed" | "cancelled" | "needs_source"
        ) {
            return Err(
                "Only failed, cancelled, or source-expired downloads can be retried.".into(),
            );
        }
        if let Some(job) = record.job.take() {
            job.cancel();
            job.join();
        }
        let mut retired_metadata = None;
        if let Some(url) = url {
            if record.torrent_metadata_sha256.take().is_some() {
                retired_metadata = record.torrent_metadata_path.take().or_else(|| {
                    self.state_path
                        .as_ref()
                        .and_then(|path| torrent_metadata_path(path, &record.id))
                });
            }
            // A refreshed link may carry credentials the first one did not;
            // provenance only ever gets narrower (D8).
            record.public_origin = record.public_origin && !policy::has_userinfo(&url);
            record.display_url = display_url(&url);
            record.view.source = record.display_url.clone();
            record.restart_url = restartable_url(&url);
            record.live_url = Some(url);
            record.live_multi_source = None;
            record.persisted_multi_source = None;
            record.live_context = RequestContext::default();
            if let Some(credential_ref) = record.credential_ref.take() {
                let _ = self.compat_store.remove(&credential_ref);
                if let Some(store) = self.browser_store.as_ref() {
                    let _ = store.remove_secret(&credential_ref);
                }
            }
        }
        // An unchanged destination keeps an automatic torrent automatic.
        if let Some(destination) = destination
            && destination != record.destination
        {
            record.destination = destination;
            record.torrent_auto = false;
            // An approval outside the grants was for the place the person saw.
            record.folder_approved = false;
        }
        // An empty field clears the checksum; anything else replaces it.
        if let Some(checksum) = checksum {
            record.view.expected_sha256 = checksum;
        }
        let live_url = record.live_url.clone().ok_or_else(|| {
            "This source included private query values. Paste a refreshed link to continue."
                .to_string()
        })?;
        if record.destination_taken() {
            record.view.state = "failed".into();
            record.view.error = Some("A file already exists at this destination.".into());
            record.view.action = Some("choose_new_path".into());
            record.view.retryable = true;
        } else {
            record.job = Some(if let Some(policy) = record.torrent_policy {
                torrent_job(record, live_url, policy)
            } else if let Some(variant_id) = record.media_variant_id.clone() {
                let tools = self
                    .media_tools()
                    .ok_or_else(|| TOOLS_MISSING.to_string())?;
                JobHandle::Media(MediaJob::create(
                    live_url,
                    variant_id,
                    record.destination.clone(),
                    tools,
                ))
            } else {
                JobHandle::File(file_job_for_record(record, live_url)?)
            });
            record.not_before_ms = None;
            record.finished_at_ms = None;
            record.view.state = "queued".into();
            record.view.bytes_received = 0;
            record.view.destination = Some(record.destination.display().to_string());
            record.view.observed_sha256 = None;
            record.view.cleanup_pending = false;
            record.view.error = None;
            record.view.action = None;
            record.view.retryable = false;
            record.view.not_before_ms = None;
            record.view.finished_at_ms = None;
        }
        // The retry went through: settle the approval.
        record.approval = None;
        if !hold.is_empty() {
            record.hold(hold);
        }
        if let Some(path) = retired_metadata {
            self.retired_torrent_metadata
                .lock()
                .expect("torrent cleanup poisoned")
                .push(path);
        }
        self.reconcile_locked(&mut state);
        self.save_locked(&mut state)?;
        Ok(find_record(&state, job_id)?.view.clone())
    }

    /// Stops a running download at its last checkpoint so it can continue
    /// later from that offset.
    ///
    /// Pausing races publication. Cancellation is refused once the engine has
    /// committed to publishing, and when that happens the download really did
    /// finish: this reports the completion instead of claiming a paused state
    /// for a file that is already on disk.
    pub fn pause(&self, job_id: &str) -> Result<JobSnapshot, String> {
        let handle = {
            let mut state = self.inner.lock().expect("desktop jobs poisoned");
            self.reconcile_locked(&mut state);
            // Paused while stopping at the disk reserve: it is paused like a
            // running download, once its worker has stopped.
            let stopping = state.space_stopped.remove(job_id);
            let record = find_record_mut(&mut state, job_id)?;
            if stopping {
                record.view.waiting_for_space = false;
                // Its worker, if this pass has not taken it to join, is
                // stopped as a running one is; otherwise it pauses as queued.
                if record.job.is_some() {
                    record.view.state = "running".into();
                }
            }
            if record.view.kind != "file" {
                return Err(
                    "Only file downloads can be paused. Video and audio downloads have to be cancelled and started again."
                        .into(),
                );
            }
            match record.view.state.as_str() {
                // Not started yet: hold it out of the queue without disturbing
                // the prepared job, so resuming costs nothing.
                "queued" | "scheduled" => {
                    record.view.state = "paused".into();
                    record.view.error = None;
                    record.view.action = None;
                    record.view.retryable = false;
                    sample_rate(record);
                    let view = record.view.clone();
                    self.save_locked(&mut state)?;
                    return Ok(view);
                }
                "running" => record.job.clone(),
                "paused" => return Ok(record.view.clone()),
                other => {
                    return Err(format!("A download that is {other} cannot be paused."));
                }
            }
        };

        // Joining the worker must happen with the queue lock released; it waits
        // for a network read to unwind and would otherwise freeze every other
        // command, including the poll that draws the interface.
        let Some(handle) = handle else {
            return Err("This download is no longer running.".into());
        };
        handle.cancel();
        handle.join();

        let mut state = self.inner.lock().expect("desktop jobs poisoned");
        let record = find_record_mut(&mut state, job_id)?;
        refresh_record(record);
        if record.view.state == "cancelled" {
            // The checkpoint was retained, so the bytes already verified stay
            // on disk and the next start resumes from that offset.
            record.job = None;
            record.view.state = "paused".into();
            record.view.error = None;
            record.view.action = None;
            record.view.retryable = false;
            record.finished_at_ms = None;
            record.view.finished_at_ms = None;
            sample_rate(record);
        }
        let view = record.view.clone();
        self.save_locked(&mut state)?;
        Ok(view)
    }

    /// Returns a paused download to the queue, continuing from its checkpoint.
    pub fn resume(&self, job_id: &str) -> Result<JobSnapshot, String> {
        let mut state = self.inner.lock().expect("desktop jobs poisoned");
        let record = find_record_mut(&mut state, job_id)?;
        if record.view.state != "paused" {
            return Err("Only a paused download can be resumed.".into());
        }
        if record.job.is_none() {
            let url = record.live_url.clone().ok_or_else(|| {
                "This source included private query values. Paste a refreshed link to continue."
                    .to_string()
            })?;
            // A recoverable job validates the retained checkpoint against the
            // source before reusing a single byte of it, so a source that
            // changed while paused restarts instead of splicing.
            record.job = Some(JobHandle::File(file_job_for_record(record, url)?));
        }
        record.view.state = "queued".into();
        record.view.error = None;
        record.view.action = None;
        record.view.retryable = false;
        record.retry_at_ms = None;
        self.reconcile_locked(&mut state);
        self.save_locked(&mut state)?;
        Ok(find_record(&state, job_id)?.view.clone())
    }

    pub fn remove(&self, job_id: &str) -> Result<(), String> {
        let mut state = self.inner.lock().expect("desktop jobs poisoned");
        let index = state
            .records
            .iter()
            .position(|record| record.id == job_id)
            .ok_or_else(|| "This download is no longer available.".to_string())?;
        let record = state.records.remove(index);
        if record.durable.reported.is_some() {
            self.durable
                .lock()
                .expect("engine state poisoned")
                .removed
                .push(RemovedJob {
                    job_id: record.id.clone(),
                    job_revision: record.durable.job_revision,
                    last_seq: record.durable.last_seq,
                });
        }
        if let Some(credential_ref) = record.credential_ref.as_deref() {
            let _ = self.compat_store.remove(credential_ref);
            if let Some(store) = self.browser_store.as_ref() {
                let _ = store.remove_secret(credential_ref);
            }
        }
        if let Some(job) = record.job {
            job.cancel();
            job.join();
        }
        if record.torrent_metadata_sha256.is_some()
            && let Some(path) = self
                .state_path
                .as_ref()
                .and_then(|state_path| torrent_metadata_path(state_path, &record.id))
        {
            self.retired_torrent_metadata
                .lock()
                .expect("torrent cleanup poisoned")
                .push(path);
        }
        self.save_locked(&mut state)?;
        Ok(())
    }
}

/// Why a video or audio request cannot run yet. The code lets every client
/// offer its own way to set the helpers up.
const TOOLS_MISSING: &str = "media.helper_unavailable: Video and audio need yt-dlp and ffmpeg, \
     which are not set up. Set them up in Settings, Video and audio, or run `fetchpath tools install`.";

#[cfg(test)]
mod characterization;
#[cfg(test)]
mod tests;
