//! Principal approvals, agent policies, helper restarts, and credentialed
//! provenance tracking.

use super::*;

impl Session {
    /// Lets a job that waits for approval run (contract D1). A size stop is
    /// joined first, so its checkpoint is quiet before anything reuses it,
    /// and the job then continues from that checkpoint.
    pub fn approve(&self, job_id: &str) -> Result<JobSnapshot, String> {
        let stopped = {
            let mut state = self.inner.lock().expect("desktop jobs poisoned");
            let record = find_record_mut(&mut state, job_id)?;
            if !record.awaiting_approval() {
                return Err("This download is not waiting for approval.".into());
            }
            record.job.take()
        };
        // Joining waits for a network read to unwind; never under the lock.
        let finished = self.join_stopped(stopped);

        let mut state = self.inner.lock().expect("desktop jobs poisoned");
        let media_tools = self.media_tools();
        let record = find_record_mut(&mut state, job_id)?;
        if !record.awaiting_approval() {
            return Err("This download is not waiting for approval.".into());
        }
        if let Some(job) = finished {
            // The size stop came after publication: the download finished.
            record.job = Some(job);
            refresh_record(record);
            let view = record.view.clone();
            self.save_locked(&mut state)?;
            return Ok(view);
        }
        let reasons = record
            .approval
            .take()
            .map(|approval| approval.reasons)
            .unwrap_or_default();
        if reasons.contains(&ApprovalReason::SizeLimit) {
            record.size_approved = true;
        }
        if reasons.contains(&ApprovalReason::OutsideGrantedFolders)
            || reasons.contains(&ApprovalReason::AskMode)
        {
            record.folder_approved = true;
        }
        record.finished_at_ms = None;
        record.view.finished_at_ms = None;
        let prepared = match record.live_url.clone() {
            None => Err((
                "needs_source",
                "Paste a refreshed link because private query values were not saved.",
                "edit_link",
            )),
            Some(_) if record.destination_taken() => Err((
                "failed",
                "A file already exists at this destination.",
                "choose_new_path",
            )),
            Some(url) if record.torrent_policy.is_some() => Ok(torrent_job(
                record,
                url,
                record.torrent_policy.expect("checked above"),
            )),
            Some(url) => match record.media_variant_id.clone() {
                Some(variant_id) => media_tools
                    .map(|tools| {
                        JobHandle::Media(MediaJob::create(
                            url,
                            variant_id,
                            record.destination.clone(),
                            tools,
                        ))
                    })
                    .ok_or((
                        "failed",
                        "Media tools are unavailable. Configure them to retry this download.",
                        "configure_media_tools",
                    )),
                // A recoverable job validates any retained checkpoint against
                // the source before reusing a byte of it.
                None => file_job_for_record(record, url)
                    .map(JobHandle::File)
                    .map_err(|_| ("failed", UNREADABLE_CHECKSUM, "check_checksum")),
            },
        };
        match prepared {
            Ok(job) => {
                record.job = Some(job);
                record.view.state = if record.not_before_ms.is_some_and(|due| due > now_ms()) {
                    "scheduled".into()
                } else {
                    "queued".into()
                };
                record.view.error = None;
                record.view.action = None;
                record.view.retryable = false;
            }
            Err((state_name, error, action)) => {
                record.view.state = state_name.into();
                record.view.error = Some(error.into());
                record.view.action = Some(action.into());
                record.view.retryable = true;
                if state_name == "failed" {
                    record.finished_at_ms = Some(now_ms());
                    record.view.finished_at_ms = record.finished_at_ms;
                }
            }
        }
        self.reconcile_locked(&mut state);
        self.save_locked(&mut state)?;
        Ok(find_record(&state, job_id)?.view.clone())
    }

    /// Refuses a job that waits for approval. It ends cancelled, and its
    /// agent is told the person declined it.
    pub fn deny(&self, job_id: &str) -> Result<JobSnapshot, String> {
        self.decline(job_id, false)
    }

    /// Ends every request nobody decided on within the expiry period
    /// (contract D6), as a denial does. Run by the engine's own pass.
    pub fn expire_approvals(&self) {
        if self.read_only.is_some() {
            return;
        }
        let now = now_ms();
        let expired: Vec<String> = {
            let state = self.inner.lock().expect("desktop jobs poisoned");
            state
                .records
                .iter()
                .filter(|record| record.approval_expired_at(now))
                .map(|record| record.id.clone())
                .collect()
        };
        for job_id in expired {
            let _ = self.decline(&job_id, true);
        }
    }

    /// Ends a request: the person declined it, or nobody decided in time.
    pub(super) fn decline(&self, job_id: &str, expired: bool) -> Result<JobSnapshot, String> {
        let stopped = {
            let mut state = self.inner.lock().expect("desktop jobs poisoned");
            let record = find_record_mut(&mut state, job_id)?;
            if !record.awaiting_approval() {
                return Err("This download is not waiting for approval.".into());
            }
            record.job.take()
        };
        let finished = self.join_stopped(stopped);
        let mut state = self.inner.lock().expect("desktop jobs poisoned");
        let record = find_record_mut(&mut state, job_id)?;
        if !record.awaiting_approval() {
            return Err("This download is not waiting for approval.".into());
        }
        if let Some(job) = finished {
            // Too late to decline: the size stop came after publication.
            record.job = Some(job);
            refresh_record(record);
            let view = record.view.clone();
            self.save_locked(&mut state)?;
            return Ok(view);
        }
        {
            if let Some(approval) = record.approval.as_mut() {
                if expired {
                    approval.expired = true;
                } else {
                    approval.denied = true;
                }
            }
            let now = now_ms();
            record.view.state = "cancelled".into();
            record.view.error = Some(if expired {
                "Nobody approved this download within 7 days.".into()
            } else {
                "The person declined this download.".into()
            });
            record.view.action = None;
            record.view.retryable = false;
            record.finished_at_ms = Some(now);
            record.view.finished_at_ms = Some(now);
            sample_rate(record);
        }
        let view = record.view.clone();
        self.save_locked(&mut state)?;
        Ok(view)
    }

    /// Cancels and joins a job taken from a record, returning it only when
    /// it had already published, so the caller reports that completion.
    pub(super) fn join_stopped(&self, stopped: Option<JobHandle>) -> Option<JobHandle> {
        let job = stopped?;
        job.cancel();
        job.join();
        job.completed().then_some(job)
    }

    /// Where a job saves, for re-checking an agent's grants.
    pub(crate) fn destination_of(&self, job_id: &str) -> Option<PathBuf> {
        let state = self.inner.lock().expect("desktop jobs poisoned");
        find_record(&state, job_id)
            .ok()
            .map(QueueRecord::grant_path)
    }

    /// Stops a running agent download whose stated or received size passed
    /// its agent's limit and holds it for approval. The stop is requested
    /// here and joined on approval, so the queue lock never waits on it.
    pub(super) fn stop_oversize_agent_jobs(&self, state: &mut QueueState) {
        let agents = self.agents.lock().expect("agents poisoned").clone();
        for record in &mut state.records {
            let Principal::Agent(agent) = &record.principal else {
                continue;
            };
            // Auto and full-access modes lift size stops, including an adapter
            // failure sampled just after the person changed the policy.
            if agents.get(agent).is_some_and(AgentPolicy::lifts_limits) {
                continue;
            }
            // A media download stopped by its byte cap has failed in the
            // adapter; for the person it is a size stop like any other.
            if record.approval.is_none()
                && record.view.state == "failed"
                && record
                    .view
                    .error
                    .as_deref()
                    .is_some_and(|error| error.starts_with("size_limit"))
            {
                record.retry_at_ms = None;
                record.hold(vec![ApprovalReason::SizeLimit]);
                continue;
            }
            if record.size_approved || record.approval.is_some() || record.view.state != "running" {
                continue;
            }
            let limit = agents
                .get(agent)
                .map_or(AgentPolicy::DEFAULT_MAX_BYTES, |policy| policy.max_bytes);
            let over = record.view.total_bytes.is_some_and(|total| total > limit)
                || record.view.bytes_received > limit;
            if !over {
                continue;
            }
            if let Some(job) = record.job.as_ref() {
                job.cancel();
            }
            record.hold(vec![ApprovalReason::SizeLimit]);
        }
    }

    /// Jobs of `principal` waiting for the person.
    pub(crate) fn pending_approvals(&self, principal: &Principal) -> usize {
        let state = self.inner.lock().expect("desktop jobs poisoned");
        state
            .records
            .iter()
            .filter(|record| &record.principal == principal && record.awaiting_approval())
            .count()
    }

    /// The finished file of a completed download and what may be done with
    /// it (contract D8). `None` while the job is anything but completed.
    pub(crate) fn published_output(&self, job_id: &str) -> Option<PublishedOutput> {
        let state = self.inner.lock().expect("desktop jobs poisoned");
        let record = find_record(&state, job_id).ok()?;
        // A stored address with userinfo is never public, even in a queue
        // saved before the refresh path narrowed `public_origin`, and the
        // origin shown never carries it.
        let userinfo = record
            .restart_url
            .as_deref()
            .is_some_and(policy::has_userinfo);
        (record.view.state == "completed").then(|| PublishedOutput {
            path: record.destination.clone(),
            owner: record.principal.clone(),
            public_origin: record.public_origin && !userinfo,
            origin: record
                .restart_url
                .as_deref()
                .map(redact_userinfo)
                .or_else(|| record.display_url.split('?').next().map(str::to_owned)),
        })
    }

    /// Marks the output of a finished credentialed job, so the marking
    /// travels with the bytes (contract D8, FP-121). Order: the hash set is
    /// saved, then the stream is written (also when the save failed, so the
    /// file still carries a marker), and only a saved hash, or a torrent's
    /// best-effort pass, sets the row's flag. Until then the live row still
    /// refuses by path. Returns whether any marker holds for the output.
    pub(super) fn mark_credentialed_output(&self, record: &mut QueueRecord) -> bool {
        let mut pending = self
            .provenance_work
            .lock()
            .expect("provenance work poisoned");
        if let Some((identity, worker)) = pending.get(&record.id) {
            let matches = identity.matches(record);
            if matches && !worker.is_finished() {
                return false;
            }
            let (_, worker) = pending.remove(&record.id).expect("pending worker");
            if matches && let Ok((marked, holds)) = worker.join() {
                record.provenance_marked = marked && holds;
                return holds;
            }
        }
        if pending.len() >= 2 {
            return false;
        }
        let identity = OutputIdentity::of(record);
        let path = identity.destination.clone();
        let observed = identity.observed_sha256.clone();
        let provenance = Arc::clone(&self.provenance);
        let wake = Arc::clone(&self.wake);
        let worker = std::thread::spawn(move || {
            let result = provenance::mark_output(&path, observed.as_deref(), &provenance);
            wake.notify();
            result
        });
        pending.insert(record.id.clone(), (identity, worker));
        false
    }

    /// Directory creation is a bounded preflight off the queue lock. A job
    /// stays queued until preparation completes and still obeys scheduling.
    pub(super) fn directory_ready(&self, parent: &Path, limit: usize) -> bool {
        if parent.is_dir() {
            return true;
        }
        let mut pending = self.directory_work.lock().expect("directory work poisoned");
        if let Some(worker) = pending.get(parent) {
            if !worker.is_finished() {
                return false;
            }
            let worker = pending.remove(parent).expect("directory worker");
            let _ = worker.join();
            return true;
        }
        pending.retain(|_, worker| !worker.is_finished());
        if pending.len() >= limit {
            return false;
        }
        let path = parent.to_path_buf();
        let wake = Arc::clone(&self.wake);
        pending.insert(
            parent.to_path_buf(),
            std::thread::spawn(move || {
                let _ = fs::create_dir_all(path);
                wake.notify();
            }),
        );
        false
    }

    /// Makes sure a finished credentialed job's output carries a marker
    /// before its row is removed (contract D8, FP-121). A job that is public,
    /// not finished, or already marked needs nothing.
    pub(crate) fn ensure_output_marked(&self, job_id: &str) -> Result<(), String> {
        let identity = {
            let state = self.inner.lock().expect("desktop jobs poisoned");
            let Some(record) = state.records.iter().find(|record| record.id == job_id) else {
                return Ok(());
            };
            if !needs_output_marker(record) {
                return Ok(());
            }
            OutputIdentity::of(record)
        };
        if self.mark_current_output(job_id, &identity)?.1 {
            Ok(())
        } else {
            Err("This download's file could not be marked as coming from a login, so it was not removed from the list. Try again.".into())
        }
    }

    pub(super) fn mark_current_output(
        &self,
        job_id: &str,
        identity: &OutputIdentity,
    ) -> Result<(bool, bool), String> {
        let result @ (marked, holds) = provenance::mark_output(
            &identity.destination,
            identity.observed_sha256.as_deref(),
            &self.provenance,
        );
        let mut state = self.inner.lock().expect("desktop jobs poisoned");
        if let Some(record) = state.records.iter_mut().find(|r| r.id == job_id) {
            if !identity.matches(record) {
                return Err(
                    "This download changed while its output was being marked. Try again.".into(),
                );
            }
            record.provenance_marked |= marked && holds;
        }
        Ok(result)
    }

    /// True when these bytes are those of a credentialed output (contract D8,
    /// FP-121), whatever the file is now called or where it sits.
    pub(crate) fn is_credentialed_content(&self, sha256: &str) -> bool {
        let pending = {
            let state = self.inner.lock().expect("desktop jobs poisoned");
            let mut unresolved = Vec::new();
            for record in state
                .records
                .iter()
                .filter(|record| needs_output_marker(record))
            {
                match record.view.observed_sha256.as_deref() {
                    Some(hash) if hash.eq_ignore_ascii_case(sha256) => return true,
                    Some(_) => {}
                    None => unresolved.push((record.id.clone(), OutputIdentity::of(record))),
                }
            }
            unresolved
        };
        for (id, identity) in pending {
            match identity.destination.try_exists() {
                Ok(false) => continue,
                Err(_) => return true,
                Ok(true) => {}
            }
            if !self
                .mark_current_output(&id, &identity)
                .is_ok_and(|(marked, holds)| marked && holds)
                && !matches!(identity.destination.try_exists(), Ok(false))
            {
                return true;
            }
        }
        self.provenance
            .lock()
            .expect("provenance poisoned")
            .contains(sha256)
    }

    /// False when the record of credentialed content could not be read, so
    /// the absence of a match proves nothing.
    pub(crate) fn provenance_readable(&self) -> bool {
        !self
            .provenance
            .lock()
            .expect("provenance poisoned")
            .unreadable()
    }

    /// The stream on the file, checked before the file is read.
    pub(crate) fn file_marker(&self, path: &Path) -> provenance::Marker {
        provenance::read_marker(path)
    }

    /// True when a download whose output is `path`, or the folder holding it
    /// (a torrent), was not credential-free, or is of a kind whose origin was
    /// never recorded as public. A file no download of this engine made is not
    /// credentialed by this test.
    pub(crate) fn is_credentialed_output(&self, path: &Path) -> bool {
        let Ok(path) = std::fs::canonicalize(path) else {
            return false;
        };
        let state = self.inner.lock().expect("desktop jobs poisoned");
        state.records.iter().any(|record| {
            !record.public_origin
                && std::fs::canonicalize(&record.destination)
                    .is_ok_and(|made| path.starts_with(made))
        })
    }

    /// Where a finished job that was not public wrote, so the engine can keep
    /// refusing that output after the job's row is removed. A job that did not
    /// finish wrote nothing there.
    pub(crate) fn credentialed_destination(&self, job_id: &str) -> Option<PathBuf> {
        let state = self.inner.lock().expect("desktop jobs poisoned");
        let record = find_record(&state, job_id).ok()?;
        (!record.public_origin && record.view.state == "completed").then(|| {
            std::fs::canonicalize(&record.destination)
                .unwrap_or_else(|_| record.destination.clone())
        })
    }

    /// The folder holding the queue and the other engine files.
    pub(crate) fn data_dir(&self) -> Option<PathBuf> {
        self.state_path
            .as_ref()
            .and_then(|path| path.parent())
            .map(Path::to_path_buf)
    }

    /// Who created a job, if it exists.
    pub(crate) fn principal_of(&self, job_id: &str) -> Option<Principal> {
        let state = self.inner.lock().expect("desktop jobs poisoned");
        find_record(&state, job_id)
            .ok()
            .map(|record| record.principal.clone())
    }

    /// An agent's policy, or the default for an agent the person has not
    /// configured.
    pub fn agent_policy(&self, agent: &AgentName) -> AgentPolicy {
        self.agents
            .lock()
            .expect("agents poisoned")
            .get(agent)
            .cloned()
            .unwrap_or_default()
    }

    pub fn agent_policies(&self) -> Vec<fetchpath_protocol::principal::AgentAccess> {
        self.agents
            .lock()
            .expect("agents poisoned")
            .iter()
            .map(
                |(agent, policy)| fetchpath_protocol::principal::AgentAccess {
                    agent: agent.clone(),
                    policy: policy.clone(),
                },
            )
            .collect()
    }

    /// Sets or removes one agent's access and saves every agent's. Its
    /// unfinished downloads that now fall outside its folders wait for the
    /// person again, a running one stopped at its checkpoint; so revoking an
    /// agent stops everything it started from continuing unapproved.
    pub fn set_agent_policy(
        &self,
        agent: AgentName,
        next: Option<AgentPolicy>,
    ) -> Result<(), String> {
        let next = next.map(policy::validated).transpose()?;
        let previous = self.agent_policy(&agent);
        let next_policy = next.clone().unwrap_or_default();
        let cap_changed = previous.lifts_limits() != next_policy.lifts_limits()
            || previous.max_bytes != next_policy.max_bytes;
        {
            let mut agents = self.agents.lock().expect("agents poisoned");
            let mut updated = agents.clone();
            match next {
                Some(policy) => updated.insert(agent.clone(), policy),
                None => updated.remove(&agent),
            };
            if let Some(path) = self.agents_path.as_ref() {
                write_json_atomically(path, &policy::AgentsFile::new(updated.clone())).map_err(
                    |error| format!("Could not save agent access at {}: {error}", path.display()),
                )?;
            }
            *agents = updated;
        }
        if !next_policy.is_full_access() {
            self.hold_outside_grants(&agent, &next_policy)?;
        }
        if cap_changed {
            self.restart_agent_helpers(&agent)?;
        }
        Ok(())
    }

    /// A torrent helper copies its cap at start. Stop and rebuild helpers
    /// when that cap changes; media can also have crossed its previous cap
    /// before the policy update. Joining happens outside the queue lock.
    pub(super) fn restart_agent_helpers(&self, agent: &AgentName) -> Result<(), String> {
        let access = self.agent_policy(agent);
        let stopped = {
            let mut state = self.inner.lock().expect("desktop jobs poisoned");
            let mut stopped = Vec::new();
            for record in &mut state.records {
                // A sampler may have held the old cap just before the policy
                // update. Lift that size reason, retaining every other hold.
                if access.lifts_limits()
                    && (access.is_full_access()
                        || policy::inside_grants(&record.grant_path(), &access.folders))
                    && record.principal == Principal::Agent(agent.clone())
                    && matches!(
                        record.job,
                        Some(JobHandle::Media(_) | JobHandle::Torrent(_))
                    )
                    && let Some(approval) = record.approval.as_mut()
                {
                    approval
                        .reasons
                        .retain(|reason| *reason != ApprovalReason::SizeLimit);
                    if approval.reasons.is_empty() {
                        record.approval = None;
                        record.view.state = "running".into();
                    }
                }
                if record.principal != Principal::Agent(agent.clone())
                    || record.size_approved
                    || record.approval.is_some()
                    || !matches!(
                        record.job,
                        Some(JobHandle::Media(_) | JobHandle::Torrent(_))
                    )
                {
                    continue;
                }
                // Include a helper which failed at the old cap but has not
                // yet been sampled into an approval hold.
                let cap_failure = record.job.as_ref().is_some_and(|job| {
                    match job {
                        JobHandle::Media(job) => job.snapshot().error,
                        JobHandle::Torrent(job) => job.snapshot().error,
                        JobHandle::File(_) => None,
                    }
                    .is_some_and(|error| error.starts_with("size_limit"))
                });
                if record.view.state != "running" && !cap_failure {
                    continue;
                }
                let job = record.job.take().expect("helper present");
                job.cancel();
                record.view.state = "queued".into();
                record.view.error = None;
                record.view.action = None;
                record.view.retryable = false;
                record.retry_at_ms = None;
                stopped.push((record.id.clone(), job));
            }
            stopped
        };
        for (_, job) in &stopped {
            job.join();
        }
        let mut state = self.inner.lock().expect("desktop jobs poisoned");
        for (id, job) in stopped {
            let Ok(record) = find_record_mut(&mut state, &id) else {
                continue;
            };
            if job.completed() {
                record.job = Some(job);
                refresh_record(record);
                continue;
            }
            // Another command may have cancelled, held or removed the row
            // while its helper stopped. Preserve that command's decision.
            if record.view.state != "queued" || record.job.is_some() || record.approval.is_some() {
                continue;
            }
            let Some(url) = record.live_url.clone() else {
                record.view.state = "needs_source".into();
                continue;
            };
            record.job = if let Some(policy) = record.torrent_policy {
                Some(torrent_job(record, url, policy))
            } else if let Some(variant) = record.media_variant_id.clone() {
                self.media_tools().map(|tools| {
                    JobHandle::Media(MediaJob::create(
                        url,
                        variant,
                        record.destination.clone(),
                        tools,
                    ))
                })
            } else {
                None
            };
            record.finished_at_ms = None;
            record.view.finished_at_ms = None;
        }
        self.reconcile_locked(&mut state);
        self.save_locked(&mut state)
    }

    /// Holds `agent`'s unfinished downloads that no longer match `policy`
    /// (outside granted folders, or all unfinished downloads in Ask mode).
    /// The stop of a running one is requested here and joined on approval, as a
    /// size stop is, so the queue lock never waits on it; a download that
    /// published first reports its completion then.
    pub(super) fn hold_outside_grants(
        &self,
        agent: &AgentName,
        policy: &AgentPolicy,
    ) -> Result<(), String> {
        if policy.is_full_access() {
            return Ok(());
        }
        let principal = Principal::Agent(agent.clone());
        let mut state = self.inner.lock().expect("desktop jobs poisoned");
        let mut held = false;
        for record in &mut state.records {
            // A failed one counts while an automatic retry would start it.
            let unfinished = match record.view.state.as_str() {
                "queued" | "scheduled" | "running" | "paused" | "needs_source" => true,
                "failed" => record.retry_at_ms.is_some(),
                _ => false,
            };
            if record.principal != principal || record.approval.is_some() || !unfinished {
                continue;
            }
            let reason = if policy.is_ask() {
                if record.folder_approved {
                    continue;
                }
                ApprovalReason::AskMode
            } else {
                if policy::inside_grants(&record.grant_path(), &policy.folders) {
                    continue;
                }
                ApprovalReason::OutsideGrantedFolders
            };
            if let Some(job) = record.job.as_ref() {
                job.cancel();
            }
            record.retry_at_ms = None;
            record.hold(vec![reason]);
            held = true;
        }
        if held {
            self.save_locked(&mut state)?;
        }
        Ok(())
    }
}
