//! Queue reconciliation, retry scheduling, disk-reserve handling, shutdown,
//! persistence commits, and browser-inbox ingestion.

use super::*;

impl Session {
    /// Asks running file downloads on a drive below its disk reserve to stop
    /// at their checkpoint (FP-101). Only the stop is requested here; the
    /// engine's own pass joins it and returns the download to the queue
    /// ([`Session::requeue_space_stopped`]). Drives are measured at most
    /// every two seconds.
    pub(super) fn stop_below_reserve(&self, state: &mut QueueState, settings: &Settings) {
        let now = now_ms();
        let last = self
            .space_checked_ms
            .load(std::sync::atomic::Ordering::SeqCst);
        if now.saturating_sub(last) < 2_000 {
            return;
        }
        self.space_checked_ms
            .store(now, std::sync::atomic::Ordering::SeqCst);
        let mut budget = self.space.budget(settings.disk_reserve_bytes);
        let QueueState {
            records,
            space_stopped,
            ..
        } = state;
        for record in records.iter_mut() {
            if record.view.state != "running" || space_stopped.contains(&record.id) {
                continue;
            }
            let Some(JobHandle::File(file)) = record.job.as_ref() else {
                continue;
            };
            if budget.below_reserve(&record.destination) {
                file.cancel();
                space_stopped.insert(record.id.clone());
                show_waiting_for_space(record);
            }
        }
    }

    /// Returns downloads stopped at the disk reserve to the queue once
    /// their worker has stopped, joining it outside the queue lock as a
    /// pause does. A download that finished first keeps its outcome. Run by
    /// the engine's own pass.
    pub fn requeue_space_stopped(&self) {
        let stopped: Vec<(String, JobHandle)> = {
            let mut state = self.inner.lock().expect("desktop jobs poisoned");
            let ids: Vec<String> = state.space_stopped.iter().cloned().collect();
            let mut taken = Vec::new();
            for id in ids {
                let Ok(record) = find_record_mut(&mut state, &id) else {
                    state.space_stopped.remove(&id);
                    continue;
                };
                refresh_record(record);
                let outcome = record.view.state.clone();
                match outcome.as_str() {
                    "running" | "cancelling" => show_waiting_for_space(record),
                    "cancelled" => {
                        show_waiting_for_space(record);
                        if let Some(job) = record.job.take() {
                            taken.push((id, job));
                        }
                    }
                    // Completed or failed before the stop took effect.
                    _ => {
                        record.view.waiting_for_space = false;
                        state.space_stopped.remove(&id);
                    }
                }
            }
            taken
        };
        if stopped.is_empty() {
            return;
        }
        for (_, job) in &stopped {
            job.join();
        }
        let mut state = self.inner.lock().expect("desktop jobs poisoned");
        for (id, job) in stopped {
            state.space_stopped.remove(&id);
            let Ok(record) = find_record_mut(&mut state, &id) else {
                continue;
            };
            if job.completed() {
                // Published before the stop reached it.
                record.job = Some(job);
                refresh_record(record);
                record.view.waiting_for_space = false;
                continue;
            }
            // The person paused or cancelled it meanwhile: that stands.
            if record.view.state != "queued" {
                record.view.waiting_for_space = false;
                continue;
            }
            // The checkpoint was retained; the next start resumes from it.
            record.view.state = "queued".into();
            record.view.waiting_for_space = true;
            record.view.error = None;
            record.view.action = None;
            record.view.retryable = false;
            record.finished_at_ms = None;
            record.view.finished_at_ms = None;
            sample_rate(record);
        }
        let _ = self.save_locked(&mut state);
    }

    pub fn cancel_all_and_join(&self) {
        let jobs: Vec<(String, JobHandle)> = {
            let state = self.inner.lock().expect("desktop jobs poisoned");
            state
                .records
                .iter()
                .filter(|record| {
                    matches!(record.view.state.as_str(), "running" | "cancelling")
                        // A size stop may still be writing its checkpoint.
                        || (record.awaiting_approval() && record.job.is_some())
                })
                .filter_map(|record| {
                    record
                        .job
                        .as_ref()
                        .cloned()
                        .map(|job| (record.id.clone(), job))
                })
                .collect()
        };
        for (_, job) in &jobs {
            job.cancel();
        }
        for (_, job) in &jobs {
            job.join();
        }

        let mut state = self.inner.lock().expect("desktop jobs poisoned");
        for (id, _) in jobs {
            let Ok(record) = find_record_mut(&mut state, &id) else {
                continue;
            };
            if record.awaiting_approval() {
                // Quiet now; approval prepares a fresh job from the checkpoint.
                if !record.job.as_ref().is_some_and(JobHandle::completed) {
                    record.job = None;
                    continue;
                }
            }
            refresh_record(record);
            if record.view.state == "cancelled"
                && let Some(url) = record.live_url.clone()
            {
                record.job = if let Some(policy) = record.torrent_policy {
                    Some(torrent_job(record, url, policy))
                } else if let Some(variant_id) = record.media_variant_id.clone() {
                    self.media_tools().map(|tools| {
                        JobHandle::Media(MediaJob::create(
                            url,
                            variant_id,
                            record.destination.clone(),
                            tools,
                        ))
                    })
                } else {
                    file_job_for_record(record, url).ok().map(JobHandle::File)
                };
                record.view.state = if record.not_before_ms.is_some_and(|due| due > now_ms()) {
                    "scheduled".into()
                } else {
                    "queued".into()
                };
                record.view.error = Some("Ready to recover after Fetchpath restarts.".into());
                record.view.action = None;
                record.view.retryable = false;
                record.finished_at_ms = None;
                record.view.finished_at_ms = None;
            }
        }
        let _ = self.save_locked(&mut state);
    }

    pub(super) fn reconcile_locked(&self, state: &mut QueueState) {
        if self.read_only.is_some() {
            // Nothing runs, is retried, or has its secrets removed.
            return;
        }
        let settings = self.settings();
        let max_active = settings.max_active_downloads;
        self.provenance_work
            .lock()
            .expect("provenance work poisoned")
            .retain(|id, (identity, _)| {
                state.records.iter().any(|record| {
                    record.id == *id && identity.matches(record) && needs_output_marker(record)
                })
            });
        for record in &mut state.records {
            refresh_record(record);
            if needs_output_marker(record) {
                self.mark_credentialed_output(record);
            }
            if record.view.state == "completed"
                && let Some(credential_ref) = record.credential_ref.take()
            {
                let _ = self.compat_store.remove(&credential_ref);
                if let Some(store) = self.browser_store.as_ref() {
                    let _ = store.remove_secret(&credential_ref);
                }
            }
        }
        // A download being stopped at the disk reserve reads as waiting for
        // space from the moment it is asked to stop, never as cancelled.
        for record in &mut state.records {
            if state.space_stopped.contains(&record.id) {
                show_waiting_for_space(record);
            }
        }
        self.stop_below_reserve(state, &settings);
        self.stop_oversize_agent_jobs(state);
        drop_stale_retry_times(&mut state.records, now_ms());
        if settings.auto_retry {
            self.schedule_automatic_retries(state, &settings);
        }
        let mut active = state
            .records
            .iter()
            .filter(|record| matches!(record.view.state.as_str(), "running" | "cancelling"))
            .count();
        let now = now_ms();
        let halted = self.halted.load(std::sync::atomic::Ordering::SeqCst);
        // What running downloads still have to write, by destination, for
        // the disk reserve; drives are measured only if something starts.
        let running: Vec<(PathBuf, u64)> = state
            .records
            .iter()
            .filter(|record| record.view.state == "running")
            .map(|record| (record.destination.clone(), remaining_bytes(&record.view)))
            .collect();
        let mut budget: Option<space::Budget> = None;
        let QueueState {
            records,
            space_stopped,
            ..
        } = state;
        // Promote any due scheduled jobs before candidate ranking so they
        // participate fairly in priority and per-host admission (FP-150).
        for record in records.iter_mut() {
            if !space_stopped.contains(&record.id)
                && record.view.state == "scheduled"
                && record.not_before_ms.is_none_or(|due| due <= now)
            {
                record.view.state = "queued".into();
            }
        }
        let mut active_per_host: HashMap<String, usize> = HashMap::new();
        for record in records.iter() {
            if record.view.state == "running"
                && let Some(host) = record_host(record)
            {
                *active_per_host.entry(host).or_insert(0) += 1;
            }
        }
        let max_per_host = settings.max_active_per_host;
        let mut tried = vec![false; records.len()];
        while active < max_active && !halted {
            // Select the highest-priority eligible queued job, breaking ties
            // by fewest currently running downloads on the same host (soft
            // per-host fairness) and then FIFO creation order.
            let next_index = records
                .iter()
                .enumerate()
                .filter(|(idx, record)| {
                    if tried[*idx] || space_stopped.contains(&record.id) {
                        return false;
                    }
                    if record.view.state != "queued"
                        || record.not_before_ms.is_some_and(|due| due > now)
                    {
                        return false;
                    }
                    if record.job.is_none() && !record.view.waiting_for_space {
                        return false;
                    }
                    if max_per_host > 0
                        && let Some(host) = record_host(record)
                        && active_per_host.get(&host).copied().unwrap_or(0) >= max_per_host
                    {
                        return false;
                    }
                    true
                })
                .min_by_key(|(idx, record)| {
                    let host_active = record_host(record)
                        .and_then(|host| active_per_host.get(&host).copied())
                        .unwrap_or(0);
                    (
                        record.priority.rank(),
                        host_active,
                        record.created_at_ms,
                        *idx,
                    )
                })
                .map(|(idx, _)| idx);
            let Some(idx) = next_index else {
                break;
            };
            tried[idx] = true;
            let record = &mut records[idx];
            // Folder grants are checked again as the job starts: a junction
            // can be pointed elsewhere between the request and now, and the
            // agent's grants may have changed. The person's approval stands.
            if let Principal::Agent(agent) = &record.principal
                && !record.folder_approved
            {
                let access = self.agent_policy(agent);
                let hold_reason = if access.is_full_access() {
                    None
                } else if access.is_ask() {
                    Some(ApprovalReason::AskMode)
                } else if !policy::inside_grants(&record.grant_path(), &access.folders) {
                    Some(ApprovalReason::OutsideGrantedFolders)
                } else {
                    None
                };
                if let Some(reason) = hold_reason {
                    // Kept, cancelled: approving joins it before the job is rebuilt.
                    if let Some(job) = record.job.as_ref() {
                        job.cancel();
                    }
                    record.view.waiting_for_space = false;
                    record.hold(vec![reason]);
                    continue;
                }
            }
            // Prepare a file's folder after approval and before reserving disk space.
            if (matches!(record.job, Some(JobHandle::File(_)))
                || (record.job.is_none() && record.live_url.is_some()))
                && let Some(parent) = record.destination.parent()
                && !parent.as_os_str().is_empty()
                && !self.directory_ready(parent, max_active)
            {
                continue;
            }
            // The disk reserve (FP-101): a download starts only when its
            // drive has room for what it still needs above the reserve,
            // after what running downloads there still need. Otherwise it
            // waits in the queue; it never fails for it.
            let needed = record
                .view
                .total_bytes
                .or_else(|| {
                    let url = record.live_url.as_deref().unwrap_or(&record.display_url);
                    self.inspected_size(url)
                })
                .map(|total| total.saturating_sub(record.view.bytes_received));
            let budget = budget.get_or_insert_with(|| {
                let mut budget = self.space.budget(settings.disk_reserve_bytes);
                for (destination, remaining) in &running {
                    budget.running(destination, *remaining);
                }
                budget
            });
            if !budget.admit(&record.destination, needed, record.view.waiting_for_space) {
                record.view.waiting_for_space = true;
                continue;
            }
            // Stopped at the reserve: continue from the checkpoint, as a
            // resume does, now that there is room.
            if record.job.is_none() {
                let Some(url) = record.live_url.clone() else {
                    record.view.waiting_for_space = false;
                    record.view.state = "needs_source".into();
                    record.view.error = Some(
                        "Paste a refreshed link because private query values were not saved."
                            .into(),
                    );
                    record.view.action = Some("edit_link".into());
                    continue;
                };
                match file_job_for_record(record, url) {
                    Ok(job) => record.job = Some(JobHandle::File(job)),
                    Err(message) => {
                        record.view.waiting_for_space = false;
                        record.view.state = "failed".into();
                        record.view.error = Some(message);
                        record.view.action = Some("retry".into());
                        record.view.retryable = true;
                        continue;
                    }
                }
            }
            record.view.waiting_for_space = false;
            let Some(job) = record.job.as_ref() else {
                continue;
            };
            // An agent's video or audio download is capped at its size limit
            // inside the adapter, since a helper can write faster than the
            // engine samples (FP-067). The person's approval lifts it.
            // Automatic mode lifts the cap (contract D7).
            let cap = match &record.principal {
                Principal::Agent(agent) if !record.size_approved => {
                    let agents = self.agents.lock().expect("agents poisoned");
                    match agents.get(agent) {
                        Some(policy) if policy.lifts_limits() => None,
                        policy => Some(
                            policy
                                .map_or(AgentPolicy::DEFAULT_MAX_BYTES, |policy| policy.max_bytes),
                        ),
                    }
                }
                _ => None,
            };
            if let (JobHandle::Media(media), Some(limit)) = (job, cap) {
                media.limit_bytes(limit);
            }
            if let (JobHandle::Torrent(torrent), Some(limit)) = (job, cap) {
                torrent.limit_bytes(limit);
            }
            if let JobHandle::File(file) = job {
                // Attach the hierarchical global + per-job token-bucket pacer
                // so settings/policy bandwidth changes take effect live (FP-150).
                let _ = file.use_pacer(Arc::new(BandwidthPacer::new(
                    Arc::clone(&self.global_pacer),
                    Some(Arc::clone(&record.job_pacer)),
                )));
                // Attach the principal-isolated public connection/DNS/TLS pool
                // partition for credential-free public-origin jobs (FP-151).
                if let Some(pool) = self.pool_for_record(record) {
                    let _ = file.use_pool(pool);
                }
                // A rule may cap the connections, decided as the job starts.
                let url = record.live_url.as_deref().unwrap_or(&record.display_url);
                let name = record
                    .destination
                    .file_name()
                    .and_then(|name| name.to_str());
                let size = record.view.total_bytes.or_else(|| self.inspected_size(url));
                let verdict = rules::decide(&settings.rules, &rules::Facts::new(url, name, size));
                if let Some(connections) = verdict
                    .matched
                    .and_then(|rule| rule.spec.then.max_connections)
                {
                    let _ = file.limit_connections(connections as usize);
                }
                if !matches!(record.principal, Principal::Agent(_))
                    && let Some(root) = self.cache_root.lock().expect("cache poisoned").clone()
                {
                    let config = Self::cache_config(&settings);
                    if record.principal.is_user()
                        && record.public_origin
                        && record.live_multi_source.is_none()
                        && let Some(reference) =
                            record.live_url.as_deref().and_then(xet::pinned_file)
                    {
                        let xet_root = root.clone();
                        let _ = file.use_materializer(move |request, staging| {
                            xet::try_pinned_file(&reference, request, staging, &xet_root, config)
                        });
                    }
                    let _ = file.use_cache(root, config);
                }
                // Paired devices are asked for the person's and the browser's
                // checksum-verified downloads only, like the cache.
                if !matches!(record.principal, Principal::Agent(_))
                    && let Some(lan) = self.lan.get()
                {
                    let peers = lan.peer_sources();
                    if !peers.is_empty() {
                        let _ = file.use_peers(peers);
                    }
                }
            }
            if let Err(code) = job.start(Arc::clone(&self.wake)) {
                record.view.state = "failed".into();
                record.view.error = Some(format!("Could not start this download ({code})."));
                record.view.action = Some("retry".into());
                record.view.retryable = true;
                record.finished_at_ms = Some(now);
                record.view.finished_at_ms = record.finished_at_ms;
                continue;
            }
            refresh_record(record);
            active += 1;
            if let Some(host) = record_host(record) {
                *active_per_host.entry(host).or_insert(0) += 1;
            }
        }
        for record in &mut state.records {
            record.view.error_code = failure_code(&record.view);
        }
    }

    /// Re-queues transport failures on a widening backoff.
    ///
    /// Only failures the engine classified as plain transport trouble qualify.
    /// A destination conflict, an invalid link, an expired private source or a
    /// missing helper all need a person to decide something, and retrying them
    /// on a timer would bury that decision under repeated identical failures.
    pub(super) fn schedule_automatic_retries(&self, state: &mut QueueState, settings: &Settings) {
        let now = now_ms();
        for record in &mut state.records {
            if record.view.state != "failed"
                || record.attempt >= settings.auto_retry_max_attempts
                || record.retry_at_ms.is_some()
            {
                continue;
            }
            // `recovery_action` returns "retry" only for failures with no
            // specific user action attached. Of those, only recognized codes
            // are retried by the queue itself (finding F2).
            if record.view.action.as_deref() != Some("retry")
                || !failure_code(&record.view).is_some_and(|code| retried_automatically(&code))
            {
                continue;
            }
            let Some(url) = record.live_url.clone() else {
                continue;
            };
            if record.destination_taken() {
                continue;
            }
            record.attempt += 1;
            let delay = settings.retry_delay_seconds(record.attempt);
            let due_at = now.saturating_add(delay.saturating_mul(1_000));
            record.job = if let Some(policy) = record.torrent_policy {
                Some(torrent_job(record, url, policy))
            } else if let Some(variant_id) = record.media_variant_id.clone() {
                let Some(tools) = self.media_tools() else {
                    record.attempt -= 1;
                    continue;
                };
                Some(JobHandle::Media(MediaJob::create(
                    url,
                    variant_id,
                    record.destination.clone(),
                    tools,
                )))
            } else {
                file_job_for_record(record, url).ok().map(JobHandle::File)
            };
            record.not_before_ms = Some(due_at);
            record.retry_at_ms = Some(due_at);
            record.finished_at_ms = None;
            record.view.state = "scheduled".into();
            record.view.not_before_ms = Some(due_at);
            record.view.finished_at_ms = None;
            record.view.attempt = record.attempt;
            record.view.action = None;
            record.view.retryable = false;
            record.view.error = Some(format!(
                "Retrying automatically (attempt {} of {}).",
                record.attempt, settings.auto_retry_max_attempts
            ));
        }
    }

    /// Stops starting jobs, for an engine that is shutting down. Running
    /// ones are then cancelled to their checkpoints by `cancel_all_and_join`
    /// and nothing takes their place.
    pub fn halt(&self) {
        self.halted.store(true, std::sync::atomic::Ordering::SeqCst);
        if let Some(lan) = self.lan.get() {
            lan.cancel_pairing();
            lan.stop_serving();
            lan.stop_listening();
        }
    }

    /// True while a job is queued, scheduled (including an automatic retry)
    /// or running: work that happens without a person. The engine stays up
    /// for it (FP-053).
    pub fn has_own_work(&self) -> bool {
        // A newer build's queue is only shown; nothing in it is waiting on us.
        if self.read_only.is_some() {
            return false;
        }
        let stats = self.stats();
        stats.running + stats.queued + stats.scheduled > 0
            || self.lan.get().is_some_and(lan::Lan::busy)
    }

    /// Aggregate figures for the statistics panel.
    pub fn stats(&self) -> QueueStats {
        let mut state = self.inner.lock().expect("desktop jobs poisoned");
        self.reconcile_locked(&mut state);
        let mut stats = QueueStats::default();
        for record in &state.records {
            let view = &record.view;
            match view.state.as_str() {
                "running" => stats.running += 1,
                "queued" => stats.queued += 1,
                "scheduled" => stats.scheduled += 1,
                "paused" => stats.paused += 1,
                "completed" => {
                    stats.completed += 1;
                    stats.completed_bytes =
                        stats.completed_bytes.saturating_add(view.bytes_received);
                }
                "failed" | "needs_source" => stats.failed += 1,
                "awaiting_approval" => stats.awaiting_approval += 1,
                _ => {}
            }
            if view.state == "running" {
                stats.active_bytes = stats.active_bytes.saturating_add(view.bytes_received);
                if let Some(rate) = view.bytes_per_second {
                    stats.combined_bytes_per_second =
                        stats.combined_bytes_per_second.saturating_add(rate);
                }
            }
        }
        stats.max_active_downloads = self.max_active();
        stats
    }

    /// Commits the queue: derives the durable events of every change since
    /// the last commit and writes records, events and ledger in one save.
    /// While a ledgered command runs it only marks the state dirty, and the
    /// command's own commit writes everything (see [`engine`]).
    pub(super) fn save_locked(&self, state: &mut QueueState) -> Result<(), String> {
        if self.read_only.is_some() {
            // Nothing changed that is ours to save.
            return Ok(());
        }
        let mut durable = self.durable.lock().expect("engine state poisoned");
        if durable.defer {
            durable.dirty = true;
            return Ok(());
        }
        durable.derive_events(&mut state.records, now_ms());
        self.write_locked(state, &mut durable)
    }

    /// Writes the queue and engine state, then hands the committed events to
    /// subscribers. Events are never shown before they are on disk.
    ///
    /// SQLite COMMIT publishes records, retained events, ledger entries, and
    /// generation metadata together. Subscribers receive events only afterward.
    pub(super) fn write_locked(
        &self,
        state: &QueueState,
        durable: &mut Durable,
    ) -> Result<(), String> {
        // The last line of defense: a newer build's queue is never written
        // over, whatever path got here.
        if let Some(reason) = self.read_only() {
            return Err(reason.to_owned());
        }
        let cutoff = durable::ledger_cutoff(now_ms());
        if let Some(path) = self.state_path.as_ref() {
            let mut engine = durable.engine.clone();
            engine.prune_ledger(cutoff);
            engine.schema_version = ENGINE_SCHEMA_VERSION;
            if durable.engine_changed {
                engine.generation = durable.pending_generation();
            }
            durable
                .store
                .as_mut()
                .ok_or("Queue store unavailable")?
                .commit(state, &engine, cutoff)
                .map_err(|error| {
                    format!(
                        "Could not save download history at {}: {error}",
                        path.display()
                    )
                })?;
            durable.engine.generation = engine.generation;
            durable.engine.ledger = engine.ledger;
            durable.engine_changed = false;
            let mut retired = self
                .retired_torrent_metadata
                .lock()
                .expect("torrent cleanup poisoned");
            if !retired.is_empty() {
                retired.retain(|snapshot| {
                    let id = snapshot
                        .file_stem()
                        .and_then(|stem| stem.to_str())
                        .unwrap_or_default();
                    if state
                        .records
                        .iter()
                        .any(|record| record.id == id && record.torrent_metadata_sha256.is_some())
                    {
                        return true;
                    }
                    match fs::remove_file(snapshot) {
                        Ok(()) => false,
                        Err(error) if error.kind() == io::ErrorKind::NotFound => false,
                        Err(_) => true,
                    }
                });
            }
        } else {
            durable.engine.prune_ledger(cutoff);
            if durable.engine_changed {
                // Nothing to write to: everything in memory counts as committed.
                durable.engine.generation = durable.pending_generation();
                durable.engine_changed = false;
            }
        }
        // Publication recovery evidence outlives the helper. Only the queue
        // commit above makes the completed row and its final path durable.
        if self.state_path.is_some() {
            for record in &state.records {
                if record.view.state == "completed"
                    && let Some(JobHandle::Torrent(job)) = &record.job
                {
                    let _ = job.acknowledge_publication();
                }
            }
        }
        durable.committed = durable.engine.generation;
        durable.broadcast();
        Ok(())
    }

    pub(super) fn ingest_browser_locked(
        &self,
        state: &mut QueueState,
    ) -> Result<Vec<(String, String)>, String> {
        let (Some(store), Some(download_dir), None) = (
            self.browser_store.as_ref(),
            self.browser_download_dir.as_ref(),
            self.read_only.as_ref(),
        ) else {
            // Read-only: captures stay in the inbox for the newer build.
            return Ok(Vec::new());
        };
        let pending = store
            .pending()
            .map_err(|error| format!("Could not read browser captures: {error}"))?;
        let mut processed = Vec::with_capacity(pending.len());
        for capture in pending {
            if let Some(existing) = state
                .records
                .iter()
                .find(|record| record.credential_ref.as_deref() == Some(&capture.credential_ref))
            {
                processed.push((capture.capture_id, existing.id.clone()));
                continue;
            }
            let secret = match store.load_secret(&capture.credential_ref) {
                Ok(secret) => secret,
                Err(_) => {
                    // One missing or unreadable secret must never poison
                    // Session::list() for the entire queue: quarantine it and
                    // continue ingesting the remaining captures.
                    let _ = store.mark_processed(&capture.capture_id, "quarantined");
                    let _ = store.remove_secret(&capture.credential_ref);
                    continue;
                }
            };
            // The person's rules decide as for any new job (FP-075).
            let verdict = self.decide_rules(&secret.url, Some(&capture.suggested_filename), None);
            let rule = verdict.matched.as_ref();
            // A page on a media site saved as a file would be its HTML, and a
            // file a rule requires a checksum for cannot start without one.
            // Both go to Add download instead, where the video is found or
            // the checksum is asked for. Their cookies are not carried over.
            if is_media_page(&secret.url)
                || rule.is_some_and(|rule| rule.spec.then.require_checksum)
            {
                if !state
                    .link_reviews
                    .iter()
                    .any(|review| review.capture_id == capture.capture_id)
                {
                    state.link_reviews.push(LinkReview {
                        capture_id: capture.capture_id,
                        credential_ref: capture.credential_ref,
                        url: secret.url,
                    });
                }
                continue;
            }
            let Ok(context) = RequestContext::new(secret.cookie_lines, secret.referer) else {
                let _ = store.mark_processed(&capture.capture_id, "quarantined");
                let _ = store.remove_secret(&capture.credential_ref);
                continue;
            };
            let folder = rule
                .and_then(|rule| rule.spec.then.folder.clone())
                .map(PathBuf::from)
                .or_else(|| self.default_folder())
                .unwrap_or_else(|| download_dir.clone());
            let destination =
                unique_browser_destination(&folder, &capture.suggested_filename, &state.records);
            let record = QueueRecord::new_with_context(
                secret.url,
                destination,
                None,
                Some(capture.credential_ref),
                context,
                None,
            );
            let job_id = record.id.clone();
            state.records.push(record);
            processed.push((capture.capture_id, job_id));
        }
        Ok(processed)
    }
}
