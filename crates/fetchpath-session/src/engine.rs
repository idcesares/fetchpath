//! Protocol v1 on the session (FP-051): commands through a durable ledger,
//! optimistic revisions, replayable event streams and coalesced progress.
//!
//! The commit path is the one place persistence ordering matters:
//!
//! 1. Under the queue lock, look the command up in the ledger (contract §5:
//!    identity before time), then check its age, its target and its
//!    `expected_revision`, and start deferring saves.
//! 2. Run the change through the session's own methods. Their saves, and any
//!    other thread's, only mark the state dirty meanwhile.
//! 3. Under the queue lock again, derive the change's events, build the
//!    result, add the ledger entry, and write everything in one save. Only
//!    then is the result returned.
//!
//! A crash before step 3's write leaves no trace of the command, so a resend
//! applies it once; a crash after it returns the stored result on resend.
//!
//! The inbox has its own file, saved before the ledger write. Each offer
//! carries the key of the command that last changed it, so a crash between
//! the two writes is answered from the inbox on resend, not applied again.

use crate::durable::{Correlating, LedgerEntry, MAX_COMMAND_AGE_MS, MAX_FUTURE_SKEW_MS};
mod inbox;
mod share;
pub use share::RelayPlan;

use crate::policy::{self, RateWindow};
use crate::{
    JobDraft, MediaDraft, MultiSourceDraft, Origin, PersistedMirror, Session, TorrentDraft,
    TorrentPolicy, error_code, now_ms, wire,
};
use fetchpath_protocol::client::{EngineClient, EventStream, StreamItem, Subscription};
use fetchpath_protocol::command::{
    Command, CommandEnvelope, ConflictPolicy, DestinationDecision, DestinationIntent, JobFilter,
    JobInput, JobRequest, Schedule,
};
use fetchpath_protocol::error::{Action, ErrorCode, ErrorScope, ProtocolError};
use fetchpath_protocol::message::{
    CommandResult, ControlOutcome, JobEvent, ProgressKind, ProgressSample, StreamPosition,
};
use fetchpath_protocol::model::{
    self, EngineStatus, InstanceInfo, JobDetails, MediaInspection, MediaVariant, MediaVariantKind,
    QueueStats, Segment,
};
use fetchpath_protocol::principal::Principal;
use fetchpath_protocol::{InstanceId, JobId, SCHEMA_VERSION, Timestamp};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// Durable events a subscriber may fall behind by before it is closed and
/// must resubscribe from its last position.
pub(crate) const MAX_PENDING_EVENTS: usize = 1_024;
/// Timer fallback for reconciliation and the progress sampling interval.
pub const TICK_INTERVAL: Duration = Duration::from_millis(250);

fn error(code: &'static str, scope: ErrorScope, message: impl Into<String>) -> ProtocolError {
    ProtocolError::new(
        ErrorCode::try_from(code.to_owned()).expect("a valid built-in code"),
        scope,
        message,
    )
}

fn unknown_job() -> ProtocolError {
    error(
        "contract.unknown_job",
        ErrorScope::Command,
        "This download is no longer available.",
    )
    .with_action(Action::RefreshClient)
}

fn transition(message: String) -> ProtocolError {
    error("contract.invalid_transition", ErrorScope::Command, message)
        .with_action(Action::RefreshClient)
}

fn input(message: String) -> ProtocolError {
    error("input.invalid_request", ErrorScope::Command, message).with_action(Action::CorrectInput)
}

/// A refusal from the rules, keeping its code (`integrity.checksum_required`).
fn ruled(message: String) -> ProtocolError {
    let code = crate::error_code(&message);
    if code == "internal.unknown" {
        return input(message);
    }
    ProtocolError::new(
        ErrorCode::try_from(code).unwrap_or(ErrorCode::INTERNAL_UNKNOWN),
        ErrorScope::Command,
        message,
    )
    .with_action(Action::CorrectInput)
}

/// A torrent that cannot find peers is refused rather than queued to fail.
fn discovery_off(person: bool) -> ProtocolError {
    error(
        "policy.discovery_off",
        ErrorScope::Command,
        if person {
            "Peer discovery is off, so this torrent cannot find peers. Turn discovery on to add it."
        } else {
            "Peer discovery is off for this torrent. Request discover_peers: it needs the person's approval."
        },
    )
    .with_action(Action::CorrectInput)
}

fn unsupported(what: &str) -> ProtocolError {
    error(
        "contract.unsupported",
        ErrorScope::Command,
        format!("{what} is not supported by this engine yet."),
    )
    .with_action(Action::UpdateSoftware)
}

/// Why nothing can change: the queue belongs to a newer Fetchpath (FP-070).
fn newer_queue(reason: &str) -> ProtocolError {
    error(
        "storage.queue_from_newer_version",
        ErrorScope::Engine,
        reason,
    )
    .with_action(Action::UpdateSoftware)
}

fn persistence(message: String) -> ProtocolError {
    let mut failure = error("internal.persistence_failed", ErrorScope::Engine, message);
    // The change is kept in memory with its ledger entry; resending the same
    // envelope returns its result once the queue can be saved again.
    failure.retryable = true;
    failure.action = Some(Action::Retry);
    failure
}

/// SHA-256 of what the command asks for, so a resend matches and a reused id
/// with a different request does not. Another principal's command never
/// matches, so its stored result is never handed over (contract D1). The
/// person's fingerprints are unchanged from before principals existed.
fn fingerprint(envelope: &CommandEnvelope, principal: &Principal) -> String {
    let canonical = if principal.is_user() {
        serde_json::to_vec(&(&envelope.payload, envelope.expected_revision))
    } else {
        serde_json::to_vec(&(&envelope.payload, envelope.expected_revision, principal))
    }
    .expect("a command always serializes");
    format!("{:x}", Sha256::digest(canonical))
}

fn check_command_age(envelope: &CommandEnvelope) -> Result<(), ProtocolError> {
    let age = now_ms() as i64 - envelope.issued_at.unix_ms();
    if age > MAX_COMMAND_AGE_MS {
        return Err(error(
            "contract.command_expired",
            ErrorScope::Command,
            "This command is too old to be carried out. Send it again.",
        )
        .with_action(Action::RefreshClient));
    }
    if -age > MAX_FUTURE_SKEW_MS {
        return Err(error(
            "contract.clock_skew",
            ErrorScope::Command,
            "This command is dated in the future. Check the computer's clock.",
        ));
    }
    Ok(())
}

fn target(command: &Command) -> Option<&JobId> {
    match command {
        Command::Start { job_id }
        | Command::Pause { job_id }
        | Command::Resume { job_id }
        | Command::Cancel { job_id, .. }
        | Command::Retry { job_id, .. }
        | Command::UpdatePolicy { job_id, .. }
        | Command::ResolveDestination { job_id, .. }
        | Command::SelectMedia { job_id, .. }
        | Command::RefreshSource { job_id, .. }
        | Command::RefreshMediaChoices { job_id }
        | Command::RemoveJob { job_id } => Some(job_id),
        _ => None,
    }
}

/// The last instant a four-digit-year timestamp can name (9999-12-31). A
/// later one could not be read back by any client (FP-104).
const LAST_SCHEDULE_MS: u64 = 253_402_300_799_999;

fn millis(timestamp: Timestamp) -> Result<u64, ProtocolError> {
    let ms = u64::try_from(timestamp.unix_ms())
        .map_err(|_| input("A schedule before 1970 cannot be used.".into()))?;
    if ms > LAST_SCHEDULE_MS {
        return Err(input(
            "A schedule after the year 9999 cannot be used.".into(),
        ));
    }
    Ok(ms)
}

/// Clears the save deferral if a command's change unwinds, so a panic cannot
/// leave every later save silently skipped.
struct DeferGuard<'a>(&'a Session);

impl Drop for DeferGuard<'_> {
    fn drop(&mut self) {
        if let Ok(mut durable) = self.0.durable.lock() {
            durable.defer = false;
        }
    }
}

/// What a change did, turned into a result once its events are derived.
enum Outcome {
    // OfferView is much larger than the other variants. Box it so the enum
    // stays small (clippy::large_enum_variant).
    Offer(Box<fetchpath_protocol::send::OfferView>),
    Inbox(Vec<fetchpath_protocol::send::OfferView>),
    Job(String),
    Jobs(Vec<String>),
    Control(ControlOutcome, String),
    BrowserCancel(String),
    Removed(String),
    Settings,
    AgentPolicies,
    Rules,
    Cache(fetchpath_protocol::model::CacheView),
    ShuttingDown,
}

impl Outcome {
    fn jobs(&self) -> HashSet<String> {
        match self {
            Self::BrowserCancel(id) | Self::Job(id) | Self::Control(_, id) | Self::Removed(id) => {
                HashSet::from([id.clone()])
            }
            Self::Jobs(ids) => ids.iter().cloned().collect(),
            Self::Settings
            | Self::Offer(_)
            | Self::Inbox(_)
            | Self::AgentPolicies
            | Self::Rules
            | Self::Cache(_)
            | Self::ShuttingDown => HashSet::new(),
        }
    }
}

pub struct Engine {
    session: Arc<Session>,
    /// Ledgered commands run one at a time.
    commands: Mutex<()>,
    started_at: Timestamp,
    sample_cursor: AtomicU64,
    /// New jobs per agent in the last hour (contract D1).
    rates: Mutex<RateWindow>,
    /// This engine's data folder identity (contract D6). `None` only for
    /// engines without one, such as in-process tests.
    instance: Option<InstanceId>,
    /// Same-machine offers (contract D8).
    inbox: Arc<Mutex<inbox::Inbox>>,
    /// Public share links and their setup (FP-117).
    sharing: share::Sharing,
}

impl Engine {
    /// Runs a LAN command and answers with the LAN's state (FP-033).
    fn lan(
        &self,
        run: impl FnOnce(&crate::lan::Lan) -> Result<fetchpath_protocol::model::LanView, String>,
    ) -> Result<CommandResult, ProtocolError> {
        self.session
            .lan()
            .and_then(run)
            .map(|lan| CommandResult::Lan { lan })
            .map_err(input)
    }

    pub fn new(session: Arc<Session>) -> Arc<Self> {
        Self::build(session, None)
    }

    /// An engine that is the instance `instance` (contract D6): it refuses a
    /// change that does not name it and any command naming another.
    pub fn with_instance(session: Arc<Session>, instance: InstanceId) -> Arc<Self> {
        Self::build(session, Some(instance))
    }

    fn build(session: Arc<Session>, instance: Option<InstanceId>) -> Arc<Self> {
        let data_dir = session.data_dir();
        let sharing = share::Sharing::load(data_dir.clone());
        let inbox = inbox::Inbox::load(data_dir);
        if let Some(notice) = inbox.notice() {
            eprintln!("fetchpath: {notice}");
        }
        Arc::new(Self {
            session,
            commands: Mutex::new(()),
            started_at: Timestamp::now(),
            sample_cursor: AtomicU64::new(0),
            rates: Mutex::new(RateWindow::default()),
            instance,
            inbox: Arc::new(Mutex::new(inbox)),
            sharing,
        })
    }

    /// Why the inbox started empty, when its file could not be used.
    pub fn inbox_notice(&self) -> Option<String> {
        self.inbox.lock().ok()?.notice().map(str::to_owned)
    }

    pub fn instance_id(&self) -> Option<&InstanceId> {
        self.instance.as_ref()
    }

    /// This engine's identity and current name, when it has an identity.
    pub fn instance(&self) -> Option<InstanceInfo> {
        self.instance.clone().map(|id| InstanceInfo {
            id,
            name: self.session.instance_name(),
        })
    }

    /// Refuses a command meant for another instance, and a change that does
    /// not say which instance it means (contract D6). Reads may leave it out.
    fn check_instance(&self, envelope: &CommandEnvelope) -> Result<(), ProtocolError> {
        let Some(own) = &self.instance else {
            return Ok(());
        };
        let meant = match &envelope.expected_instance_id {
            Some(meant) => meant,
            None if !envelope.payload.changes_state() => return Ok(()),
            None => {
                return Err(error(
                    "contract.wrong_instance",
                    ErrorScope::Command,
                    "This change does not say which Fetchpath it is for. Update or restart the app that sent it.",
                )
                .with_action(Action::SelectInstance));
            }
        };
        if meant == own {
            return Ok(());
        }
        Err(error(
            "contract.wrong_instance",
            ErrorScope::Command,
            format!(
                "This command was meant for another Fetchpath, not {}. Choose the one you mean and try again.",
                self.session.instance_name()
            ),
        )
        .with_action(Action::SelectInstance))
    }

    pub fn session(&self) -> &Arc<Session> {
        &self.session
    }

    /// Runs one command for the person.
    pub fn execute(&self, envelope: &CommandEnvelope) -> Result<CommandResult, ProtocolError> {
        self.execute_as(&Principal::User, envelope)
    }

    /// Runs one command for `principal`, within what it may do (contract
    /// D1). Queries answer from the current state; changes go through the
    /// ledger and are acknowledged only after they commit.
    pub fn execute_as(
        &self,
        principal: &Principal,
        envelope: &CommandEnvelope,
    ) -> Result<CommandResult, ProtocolError> {
        if envelope.schema_version != SCHEMA_VERSION {
            return Err(ProtocolError::unsupported_version(envelope.schema_version));
        }
        if matches!(
            envelope.payload,
            Command::SubscribeJob { .. } | Command::SubscribeQueue { .. }
        ) {
            return Err(ProtocolError::malformed(
                "a subscription is opened with subscribe, not execute",
            ));
        }
        self.check_instance(envelope)?;
        policy::authorize(principal, &envelope.payload)?;
        if !envelope.payload.is_mutating() {
            return self.query(principal, &envelope.payload);
        }
        if self.session.read_only().is_some() {
            // Nothing is ledgered either: that would write the engine file.
            return match envelope.payload {
                Command::EngineShutdown => {
                    self.session.cancel_all_and_join();
                    Ok(CommandResult::ShuttingDown)
                }
                _ => Err(self.read_only_error().expect("read-only")),
            };
        }
        let _serial = self
            .commands
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        // Credential mutations are serialized with enqueue but neither the
        // request (including ciphertext) nor its reply enters the ledger.
        match &envelope.payload {
            Command::RegisterCompatibilityCredential { sealed } => {
                check_command_age(envelope)?;
                let (url, context) =
                    crate::compat_store::open_ipc(sealed.expose()).map_err(|message| {
                        error("compat.invalid_credential", ErrorScope::Command, message)
                    })?;
                let credential_ref = self
                    .session
                    .register_compatibility_credential(&url, context)
                    .map_err(|message| {
                        error("compat.invalid_credential", ErrorScope::Command, message)
                    })?;
                return Ok(CommandResult::CompatibilityCredentialRegistered { credential_ref });
            }
            Command::ForgetCompatibilityCredential { credential_ref } => {
                check_command_age(envelope)?;
                self.session
                    .forget_compatibility_credential(credential_ref.as_str())
                    .map_err(|message| {
                        error("compat.forget_refused", ErrorScope::Command, message)
                    })?;
                return Ok(CommandResult::CompatibilityCredentialForgotten);
            }
            _ => {}
        }
        let fingerprint = fingerprint(envelope, principal);
        let command_key = format!(
            "{}:{}:{fingerprint}",
            envelope.client_id, envelope.command_id
        );

        // Step 1: identity, time, target and revision, then defer saves.
        {
            let state = self.session.inner.lock().expect("desktop jobs poisoned");
            let mut durable = self.session.durable.lock().expect("engine state poisoned");
            if let Some(entry) = durable.engine.ledger.iter().find(|entry| {
                entry.client_id == envelope.client_id && entry.command_id == envelope.command_id
            }) {
                if entry.fingerprint != fingerprint {
                    return Err(error(
                        "contract.idempotency_conflict",
                        ErrorScope::Command,
                        "This command id was already used for a different request.",
                    )
                    .with_action(Action::RefreshClient));
                }
                let result = entry.result.clone();
                // An entry whose first write failed is answered only once it
                // is on disk: nothing is acknowledged before it commits.
                if entry.generation > durable.committed {
                    self.session
                        .write_locked(&state, &mut durable)
                        .map_err(persistence)?;
                }
                return Ok(result);
            }
            check_command_age(envelope)?;
            if let Some(job_id) = target(&envelope.payload) {
                let record = state
                    .records
                    .iter()
                    .find(|record| record.id == job_id.as_str())
                    // Another principal's job answers as if it did not exist.
                    .filter(|record| principal.is_person() || record.principal == *principal)
                    .ok_or_else(unknown_job)?;
                if let Some(expected) = envelope.expected_revision
                    && expected != record.durable.job_revision
                {
                    let mut conflict = error(
                        "contract.revision_conflict",
                        ErrorScope::Command,
                        "This download changed since it was last shown. Refresh and try again.",
                    )
                    .with_action(Action::RefreshClient);
                    conflict.current_revision = Some(record.durable.job_revision);
                    return Err(conflict);
                }
            }
            durable.defer = true;
        }
        // Saves resume even if the change panics.
        let deferring = DeferGuard(&self.session);

        // Step 2: the change.
        let applied = self.apply(principal, &envelope.payload, &command_key);

        // Step 3: one commit for the change, its events and its ledger entry.
        let mut state = self.session.inner.lock().expect("desktop jobs poisoned");
        let mut durable = self.session.durable.lock().expect("engine state poisoned");
        durable.defer = false;
        std::mem::forget(deferring);
        let outcome = match applied {
            Ok(outcome) => outcome,
            Err(failure) => {
                // A refused command changes nothing it owns, but saves held
                // back meanwhile still have to reach the disk.
                if std::mem::take(&mut durable.dirty) {
                    durable.derive_events(&mut state.records, now_ms());
                    let _ = self.session.write_locked(&state, &mut durable);
                }
                return Err(failure);
            }
        };
        durable.correlation = Some(Correlating {
            command_id: envelope.command_id.clone(),
            jobs: outcome.jobs(),
        });
        durable.derive_events(&mut state.records, now_ms());
        durable.correlation = None;
        let snapshot_of = |id: &str| {
            state
                .records
                .iter()
                .find(|record| record.id == id)
                .map(wire::snapshot)
                .ok_or_else(unknown_job)
        };
        let result = match &outcome {
            Outcome::Offer(offer) => Ok(CommandResult::Offer {
                offer: offer.as_ref().clone(),
            }),
            Outcome::Inbox(offers) => Ok(CommandResult::Inbox {
                offers: offers.clone(),
            }),
            Outcome::BrowserCancel(_) => Ok(CommandResult::BrowserCaptureStatus {
                disposition: "stopping".into(),
            }),
            Outcome::Job(id) => snapshot_of(id).map(|job| CommandResult::Job { job }),
            Outcome::Jobs(ids) => ids
                .iter()
                .map(|id| snapshot_of(id))
                .collect::<Result<Vec<_>, _>>()
                .map(|jobs| CommandResult::Jobs { jobs }),
            Outcome::Control(control, id) => snapshot_of(id).map(|job| CommandResult::Control {
                outcome: *control,
                job,
            }),
            Outcome::Removed(id) => JobId::try_from(id.as_str())
                .map(|job_id| CommandResult::Removed { job_id })
                .map_err(|_| unknown_job()),
            Outcome::Settings => Ok(CommandResult::Settings {
                view: wire::settings_view(
                    &self.session.settings(),
                    self.session.settings_repaired(),
                ),
            }),
            Outcome::AgentPolicies => Ok(CommandResult::AgentPolicies {
                policies: self.session.agent_policies(),
            }),
            Outcome::Rules => Ok(CommandResult::Rules {
                rules: self.session.rules(),
            }),
            Outcome::Cache(cache) => Ok(CommandResult::Cache {
                cache: cache.clone(),
            }),
            Outcome::ShuttingDown => Ok(CommandResult::ShuttingDown),
        };
        let result = match result {
            Ok(result) => result,
            Err(failure) => {
                // The job vanished between the change and its commit (the
                // desktop removed it). The change and its events still reach
                // the disk; the command is not recorded.
                durable.dirty = false;
                let _ = self.session.write_locked(&state, &mut durable);
                return Err(failure);
            }
        };
        durable.record(LedgerEntry {
            client_id: envelope.client_id.clone(),
            command_id: envelope.command_id.clone(),
            fingerprint,
            received_at_ms: now_ms(),
            generation: 0,
            result: result.clone(),
        });
        durable.dirty = false;
        self.session
            .write_locked(&state, &mut durable)
            .map_err(persistence)?;
        drop(durable);
        drop(state);
        self.wake();
        Ok(result)
    }

    fn state_of(&self, job_id: &str) -> Option<String> {
        let state = self.session.inner.lock().expect("desktop jobs poisoned");
        state
            .records
            .iter()
            .find(|record| record.id == job_id)
            .map(|record| record.view.state.clone())
    }

    /// Who a new job is for and whether it must wait for approval. Refuses
    /// what an agent may never ask for, even with approval.
    /// The destination after the person's rules (FP-064), for every
    /// principal and before an agent's grant is checked: a bare file name is
    /// placed in the matching rule's folder or the default folder, and a
    /// rule may require a checksum.
    fn ruled_destination(
        &self,
        source: &JobInput,
        destination: &DestinationIntent,
        expected_sha256: &Option<String>,
        media: bool,
    ) -> Result<DestinationIntent, ProtocolError> {
        let url = match source {
            JobInput::Url { url } => url.expose(),
            JobInput::Mirrors { mirrors, .. } => {
                let Some(first) = mirrors.first() else {
                    return Ok(destination.clone());
                };
                first.url.expose()
            }
            _ => return Ok(destination.clone()),
        };
        let path = self
            .session
            .apply_rules(url, &destination.path, expected_sha256.as_deref(), media)
            .map_err(ruled)?;
        Ok(DestinationIntent {
            path,
            conflict: destination.conflict,
        })
    }

    fn origin(
        &self,
        principal: &Principal,
        source: &JobInput,
        destination: &DestinationIntent,
    ) -> Result<Origin, ProtocolError> {
        if principal.device().is_some() {
            policy::check_device_input(source)?;
            if destination.conflict != ConflictPolicy::Ask {
                return Err(policy::device_replace_not_allowed());
            }
            let path = crate::validated_destination(&destination.path).map_err(input)?;
            let choices: Vec<String> = self
                .session
                .folder_choices()
                .into_iter()
                .map(|choice| choice.path)
                .collect();
            if !policy::inside_grants(&path, &choices) {
                return Err(policy::outside_folder_choices());
            }
        }
        let Principal::Agent(agent) = principal else {
            return Ok(Origin {
                principal: principal.clone(),
                approval: Vec::new(),
            });
        };
        policy::check_agent_input(source)?;
        if destination.conflict != ConflictPolicy::Ask {
            return Err(policy::replace_not_allowed());
        }
        if self.session.pending_approvals(principal) >= policy::MAX_PENDING_APPROVALS {
            return Err(policy::too_many_pending());
        }
        let path = crate::validated_destination(&destination.path).map_err(input)?;
        let access = self.session.agent_policy(agent);
        let rate_exceeded = self
            .rates
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .exceeded(agent, access.max_new_jobs_per_hour, now_ms());
        Ok(Origin {
            principal: principal.clone(),
            approval: policy::creation_reasons(&path, &access, rate_exceeded),
        })
    }

    /// Why an agent's changed job must wait, from its destination and the
    /// agent's current grants. Refused when too many already wait.
    fn agent_hold(
        &self,
        principal: &Principal,
        destination: &std::path::Path,
    ) -> Result<Vec<fetchpath_protocol::principal::ApprovalReason>, ProtocolError> {
        let Principal::Agent(agent) = principal else {
            return Ok(Vec::new());
        };
        let reasons =
            policy::creation_reasons(destination, &self.session.agent_policy(agent), false);
        if !reasons.is_empty()
            && self.session.pending_approvals(principal) >= policy::MAX_PENDING_APPROVALS
        {
            return Err(policy::too_many_pending());
        }
        Ok(reasons)
    }

    /// The hold for an agent's retry of an existing job, re-checked against
    /// its current grants.
    fn retry_hold(
        &self,
        principal: &Principal,
        job_id: &JobId,
    ) -> Result<Vec<fetchpath_protocol::principal::ApprovalReason>, ProtocolError> {
        // A device retries as the person, but an agent's job stays under that
        // agent's current grants, so a browser cannot carry it past them.
        let owner = match principal {
            Principal::Device(_) => self.session.principal_of(job_id.as_str()),
            _ => Some(principal.clone()),
        };
        match (self.session.destination_of(job_id.as_str()), owner) {
            (Some(destination), Some(owner)) if !owner.is_user() => {
                self.agent_hold(&owner, &destination)
            }
            _ => Ok(Vec::new()),
        }
    }

    /// Counts a job an agent created against its hourly rate.
    fn created(&self, principal: &Principal) {
        if let Principal::Agent(agent) = principal {
            self.rates
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .record(agent, now_ms());
        }
    }

    fn apply(
        &self,
        principal: &Principal,
        command: &Command,
        key: &str,
    ) -> Result<Outcome, ProtocolError> {
        let session = &self.session;
        match command {
            Command::CreateJob { request } => match request {
                JobRequest::File {
                    input: source,
                    destination,
                    not_before,
                    expected_sha256,
                } => {
                    let destination =
                        &self.ruled_destination(source, destination, expected_sha256, false)?;
                    let origin = self.origin(principal, source, destination)?;
                    if destination.conflict != ConflictPolicy::Ask {
                        return Err(unsupported("Replacing an existing file"));
                    }
                    let due = not_before.map(millis).transpose()?;
                    let job = match source {
                        JobInput::Url { url } => {
                            let created = session
                                .enqueue_for(
                                    vec![JobDraft {
                                        url: url.expose().to_owned(),
                                        destination: destination.path.clone(),
                                        not_before_ms: due,
                                        checksum: expected_sha256.clone(),
                                    }],
                                    &origin,
                                )
                                .map_err(input)?;
                            created
                                .into_iter()
                                .next()
                                .ok_or_else(|| input("The download was not queued.".into()))?
                        }
                        JobInput::Mirrors {
                            mirrors,
                            expected_bytes,
                            piece_length,
                            piece_sha256s,
                        } => session
                            .enqueue_multi_source_for(
                                MultiSourceDraft {
                                    mirrors: mirrors
                                        .iter()
                                        .map(|mirror| PersistedMirror {
                                            url: mirror.url.expose().to_owned(),
                                            priority: mirror.priority.unwrap_or(100),
                                            location: mirror.location.clone(),
                                        })
                                        .collect(),
                                    destination: destination.path.clone(),
                                    not_before_ms: due,
                                    checksum: expected_sha256.clone(),
                                    expected_bytes: *expected_bytes,
                                    piece_length: *piece_length,
                                    piece_sha256s: piece_sha256s.clone(),
                                },
                                &origin,
                            )
                            .map_err(input)?,
                        JobInput::MetalinkFile { path, file_index } => session
                            .enqueue_metalink_file_for(
                                std::path::Path::new(path),
                                &destination.path,
                                *file_index,
                                due,
                                expected_sha256.clone(),
                                &origin,
                            )
                            .map_err(input)?,
                        JobInput::CredentialRef { credential_ref } => session
                            .enqueue_credential_ref_for(
                                credential_ref.as_str(),
                                &destination.path,
                                due,
                                expected_sha256.clone(),
                                &origin,
                            )
                            .map_err(input)?,
                        _ => return Err(unsupported("Creating a job from this input")),
                    };
                    self.created(principal);
                    Ok(Outcome::Job(job.job_id))
                }
                JobRequest::Media {
                    input: source,
                    destination,
                    not_before,
                    variant_id,
                    quality_label,
                } => {
                    if principal.device().is_some() {
                        return Err(policy::device_adds_files_only());
                    }
                    let destination = &self.ruled_destination(source, destination, &None, true)?;
                    let origin = self.origin(principal, source, destination)?;
                    let JobInput::Url { url } = source else {
                        return Err(unsupported("Creating a job from a stored request"));
                    };
                    if destination.conflict != ConflictPolicy::Ask {
                        return Err(unsupported("Replacing an existing file"));
                    }
                    let job = session
                        .enqueue_media_for(
                            MediaDraft {
                                url: url.expose().to_owned(),
                                variant_id: variant_id.clone(),
                                quality_label: quality_label.clone(),
                                destination: destination.path.clone(),
                                not_before_ms: not_before.map(millis).transpose()?,
                            },
                            &origin,
                        )
                        .map_err(input)?;
                    self.created(principal);
                    Ok(Outcome::Job(job.job_id))
                }
                JobRequest::Torrent {
                    input: source,
                    destination,
                    not_before,
                    discover_peers,
                    upload,
                } => {
                    if matches!(principal, Principal::Browser) {
                        return Err(unsupported("Browser captures cannot start peer discovery"));
                    }
                    if principal.device().is_some() {
                        return Err(policy::device_adds_files_only());
                    }
                    // A person's torrent discovers peers unless they turn it
                    // off. An agent never gets discovery implicitly, and upload
                    // is explicit for everyone.
                    let discover_peers = discover_peers.unwrap_or(principal.is_user());
                    if !discover_peers {
                        return Err(discovery_off(principal.is_user()));
                    }
                    if destination.conflict != ConflictPolicy::Ask {
                        return Err(unsupported("Replacing an existing torrent destination"));
                    }
                    // The person's rules and the default folder first, so an
                    // agent's grants are checked against where the torrent will
                    // really go: a bare or empty destination is only a root.
                    let (resolved, auto) = session
                        .resolve_torrent_destination(
                            match source {
                                JobInput::Url { url } => Some(url.expose()),
                                _ => None,
                            },
                            &destination.path,
                        )
                        .map_err(ruled)?;
                    let destination = &DestinationIntent {
                        path: resolved,
                        conflict: destination.conflict,
                    };
                    // The grant covers what is saved inside it, so an automatic
                    // root is checked as a folder the engine will add to it.
                    let origin_destination = DestinationIntent {
                        path: if auto {
                            std::path::Path::new(&destination.path)
                                .join("torrent")
                                .display()
                                .to_string()
                        } else {
                            destination.path.clone()
                        },
                        conflict: destination.conflict,
                    };
                    let mut origin = self.origin(principal, source, &origin_destination)?;
                    if !principal.is_user() {
                        // Auto lifts peer discovery inside granted folders; full access
                        // lifts both peer discovery and upload prompts (explicit opt-in).
                        let access = match principal {
                            Principal::Agent(agent) => Some(self.session.agent_policy(agent)),
                            _ => None,
                        };
                        let lifts_discovery = access
                            .as_ref()
                            .is_some_and(fetchpath_protocol::principal::AgentPolicy::lifts_limits);
                        let lifts_upload = access.as_ref().is_some_and(
                            fetchpath_protocol::principal::AgentPolicy::is_full_access,
                        );
                        if !lifts_discovery {
                            origin
                                .approval
                                .push(fetchpath_protocol::principal::ApprovalReason::PeerDiscovery);
                        }
                        if *upload && !lifts_upload {
                            origin
                                .approval
                                .push(fetchpath_protocol::principal::ApprovalReason::PeerUpload);
                        }
                    }
                    let policy = TorrentPolicy {
                        discover_peers,
                        upload: *upload,
                    };
                    let due = not_before.map(millis).transpose()?;
                    let job = match source {
                        JobInput::Url { url } => session.enqueue_torrent_for(
                            TorrentDraft {
                                source: url.expose().to_owned(),
                                destination: destination.path.clone(),
                                not_before_ms: due,
                                policy,
                                auto,
                            },
                            &origin,
                        ),
                        JobInput::TorrentFile { path } => session.enqueue_torrent_file_for(
                            std::path::Path::new(path),
                            &destination.path,
                            auto,
                            due,
                            policy,
                            &origin,
                        ),
                        _ => return Err(unsupported("Creating a torrent from a stored request")),
                    }
                    .map_err(input)?;
                    self.created(principal);
                    Ok(Outcome::Job(job.job_id))
                }
            },
            Command::CreateJobs { requests } => {
                // All or none (finding F4): the session checks every draft
                // before it queues any. The person gets here, locally or
                // through a device, whose every destination is checked.
                let mut drafts = Vec::with_capacity(requests.len());
                let mut origin = None;
                for request in requests {
                    let JobRequest::File {
                        input: source,
                        destination,
                        not_before,
                        expected_sha256,
                    } = request
                    else {
                        return Err(unsupported("Adding video or audio in a batch"));
                    };
                    let destination =
                        &self.ruled_destination(source, destination, expected_sha256, false)?;
                    let checked = self.origin(principal, source, destination)?;
                    origin.get_or_insert(checked);
                    let JobInput::Url { url } = source else {
                        return Err(unsupported("Creating a job from a stored request"));
                    };
                    if destination.conflict != ConflictPolicy::Ask {
                        return Err(unsupported("Replacing an existing file"));
                    }
                    drafts.push(JobDraft {
                        url: url.expose().to_owned(),
                        destination: destination.path.clone(),
                        not_before_ms: not_before.map(millis).transpose()?,
                        checksum: expected_sha256.clone(),
                    });
                }
                let origin =
                    origin.ok_or_else(|| input("Add at least one download address.".into()))?;
                let created = session.enqueue_for(drafts, &origin).map_err(input)?;
                self.created(principal);
                Ok(Outcome::Jobs(
                    created.into_iter().map(|job| job.job_id).collect(),
                ))
            }
            Command::Start { job_id } => session
                .start_now(job_id.as_str())
                .map(|job| Outcome::Job(job.job_id))
                .map_err(transition),
            Command::Pause { job_id } => {
                let id = job_id.as_str();
                match self.state_of(id).as_deref() {
                    None => Err(unknown_job()),
                    Some("completed" | "cancelled") => Ok(Outcome::Control(
                        ControlOutcome::AlreadyTerminal,
                        id.to_owned(),
                    )),
                    Some("paused" | "failed" | "awaiting_approval") => {
                        Ok(Outcome::Control(ControlOutcome::NoOp, id.to_owned()))
                    }
                    Some("cancelling") => Ok(Outcome::Control(
                        ControlOutcome::CancelInProgress,
                        id.to_owned(),
                    )),
                    Some(_) => {
                        let view = session.pause(id).map_err(transition)?;
                        let control = if view.state == "completed" {
                            ControlOutcome::TooLate
                        } else {
                            ControlOutcome::Accepted
                        };
                        Ok(Outcome::Control(control, id.to_owned()))
                    }
                }
            }
            Command::Resume { job_id } => session
                .resume(job_id.as_str())
                .map(|job| Outcome::Job(job.job_id))
                .map_err(transition),
            Command::CancelBrowserCapture { capture_id } => {
                let id = session
                    .browser_store
                    .as_ref()
                    .and_then(|store| store.processed_job(capture_id))
                    .ok_or_else(unknown_job)?;
                {
                    let state = session.inner.lock().expect("desktop jobs poisoned");
                    if !state.records.iter().any(|r| {
                        r.id == id && r.credential_ref.as_deref() == Some(capture_id.as_str())
                    }) {
                        return Err(unknown_job());
                    }
                }
                let stop = session.cancel(&id).map_err(transition)?;
                if stop.outcome != "accepted" && stop.job.state != "cancelling" {
                    return Err(transition(
                        "The browser transfer changed while stopping.".into(),
                    ));
                }
                Ok(Outcome::BrowserCancel(id))
            }
            Command::Cancel {
                job_id,
                retain_partial,
            } => {
                if *retain_partial {
                    return Err(unsupported("Keeping a partial file on cancel"));
                }
                self.cancel(job_id.as_str())
            }
            Command::Retry {
                job_id,
                expected_sha256,
            } => {
                // Replacing what the bytes must match is the person's call.
                if expected_sha256.is_some() && !principal.is_user() {
                    return Err(policy::not_permitted(principal, command));
                }
                let hold = self.retry_hold(principal, job_id)?;
                session
                    .retry_as(
                        job_id.as_str(),
                        None,
                        None,
                        expected_sha256.clone(),
                        principal,
                        hold,
                    )
                    .map(|job| Outcome::Job(job.job_id))
                    .map_err(transition)
            }
            Command::UpdatePolicy { job_id, patch } => {
                if !principal.is_person() {
                    if patch.priority == Some(model::JobPriority::High) {
                        return Err(policy::not_permitted(principal, command));
                    }
                    if let Some(requested) = patch.max_bytes_per_second
                        && let Some(current_cap) = session.job_bandwidth_limit(job_id.as_str())
                        && (requested == 0 || requested > current_cap)
                    {
                        return Err(policy::not_permitted(principal, command));
                    }
                }
                if patch.schedule.is_none()
                    && patch.priority.is_none()
                    && patch.max_bytes_per_second.is_none()
                {
                    return Ok(Outcome::Job(job_id.as_str().to_owned()));
                }
                let schedule = match &patch.schedule {
                    None => None,
                    Some(Schedule::Now) => Some(None),
                    Some(Schedule::At { not_before }) => Some(Some(millis(*not_before)?)),
                };
                session
                    .update_policy(
                        job_id.as_str(),
                        schedule,
                        patch.priority,
                        patch.max_bytes_per_second,
                    )
                    .map(|job| Outcome::Job(job.job_id))
                    .map_err(transition)
            }
            Command::ResolveDestination { job_id, decision } => match decision {
                DestinationDecision::ChooseNewPath {
                    path,
                    expected_sha256,
                } => {
                    if expected_sha256.is_some() && !principal.is_user() {
                        return Err(policy::not_permitted(principal, command));
                    }
                    // An agent's new path is held by its grants like a new job.
                    let hold = if principal.is_user() {
                        Vec::new()
                    } else {
                        let target = crate::validated_destination(path).map_err(input)?;
                        self.agent_hold(principal, &target)?
                    };
                    session
                        .retry_as(
                            job_id.as_str(),
                            None,
                            Some(path.clone()),
                            expected_sha256.clone(),
                            principal,
                            hold,
                        )
                        .map(|job| Outcome::Job(job.job_id))
                        .map_err(input)
                }
                DestinationDecision::Cancel => self.cancel(job_id.as_str()),
                DestinationDecision::ReplaceExisting => {
                    Err(unsupported("Replacing an existing file"))
                }
            },
            Command::SelectMedia { .. } => {
                Err(unsupported("Choosing a media format after creation"))
            }
            Command::RefreshMediaChoices { .. } => Err(unsupported("Refreshing media choices")),
            Command::RefreshSource {
                job_id,
                source,
                destination,
                expected_sha256,
            } => {
                if !principal.is_user() {
                    if expected_sha256.is_some() || destination.is_some() {
                        return Err(policy::not_permitted(principal, command));
                    }
                    policy::check_agent_input(source)?;
                }
                let JobInput::Url { url } = source else {
                    return Err(unsupported("Refreshing from a stored request"));
                };
                let hold = self.retry_hold(principal, job_id)?;
                session
                    .retry_as(
                        job_id.as_str(),
                        Some(url.expose().to_owned()),
                        destination.clone(),
                        expected_sha256.clone(),
                        principal,
                        hold,
                    )
                    .map(|job| Outcome::Job(job.job_id))
                    .map_err(input)
            }
            Command::RemoveJob { job_id } => {
                // Removing the row must not make a credentialed output look
                // like a file nobody downloaded.
                session
                    .ensure_output_marked(job_id.as_str())
                    .map_err(input)?;
                if let Some(output) = session.credentialed_destination(job_id.as_str()) {
                    self.inbox
                        .lock()
                        .expect("inbox poisoned")
                        .remember_credentialed(output)
                        .map_err(input)?;
                }
                session
                    .remove(job_id.as_str())
                    .map(|()| Outcome::Removed(job_id.as_str().to_owned()))
                    .map_err(transition)
            }
            Command::UpdateSettings { settings } => {
                let next = wire::session_settings(settings, &session.settings());
                session.update_settings(next).map_err(input)?;
                Ok(Outcome::Settings)
            }
            Command::ApproveJob { job_id } => session
                .approve(job_id.as_str())
                .map(|job| Outcome::Job(job.job_id))
                .map_err(transition),
            Command::DenyJob { job_id } => session
                .deny(job_id.as_str())
                .map(|job| Outcome::Job(job.job_id))
                .map_err(transition),
            Command::SetAgentPolicy { agent, policy } => {
                session
                    .set_agent_policy(agent.clone(), policy.clone())
                    .map_err(input)?;
                Ok(Outcome::AgentPolicies)
            }
            Command::AddRule { rule, position } => {
                session
                    .add_rule((**rule).clone(), *position)
                    .map_err(input)?;
                Ok(Outcome::Rules)
            }
            Command::RemoveRule { rule_id } => {
                session.remove_rule(*rule_id).map_err(input)?;
                Ok(Outcome::Rules)
            }
            Command::ClearCache => session.clear_cache().map(Outcome::Cache).map_err(input),
            Command::EngineShutdown => {
                session.cancel_all_and_join();
                Ok(Outcome::ShuttingDown)
            }
            Command::OfferFile { .. }
            | Command::AcceptOffer { .. }
            | Command::DeclineOffer { .. }
            | Command::WithdrawOffer { .. } => self.apply_inbox(principal, command, key),
            _ => Err(ProtocolError::malformed("not a change")),
        }
    }

    /// The refusal every change gets while the queue is a newer build's.
    fn read_only_error(&self) -> Option<ProtocolError> {
        match self.session.read_only.as_ref()? {
            super::ReadOnlyQueue::Newer(reason) => Some(newer_queue(reason)),
            reason @ super::ReadOnlyQueue::Corrupt => Some(error(
                "storage.queue_corrupt",
                ErrorScope::Engine,
                reason.message(),
            )),
        }
    }

    fn cancel(&self, job_id: &str) -> Result<Outcome, ProtocolError> {
        let response = self.session.cancel(job_id).map_err(transition)?;
        let control = match response.outcome {
            "accepted" => ControlOutcome::Accepted,
            "too_late" => ControlOutcome::TooLateToCancel,
            "already_terminal" => ControlOutcome::AlreadyTerminal,
            _ => ControlOutcome::Unknown,
        };
        Ok(Outcome::Control(control, job_id.to_owned()))
    }

    /// Reconciles, commits and returns every job's snapshot, newest first.
    fn snapshots(&self) -> Result<Vec<model::JobSnapshot>, ProtocolError> {
        self.session.list().map_err(persistence)?;
        let state = self.session.inner.lock().expect("desktop jobs poisoned");
        Ok(state.records.iter().rev().map(wire::snapshot).collect())
    }

    fn query(
        &self,
        principal: &Principal,
        command: &Command,
    ) -> Result<CommandResult, ProtocolError> {
        use fetchpath_protocol::model::JobState as S;
        // An agent sees only the jobs it created (contract D1); the person
        // through a signed-in device sees them all (D6).
        let visible =
            |job: &model::JobSnapshot| principal.is_person() || job.principal == *principal;
        match command {
            Command::ListInbox => match self.apply_inbox(principal, command, "")? {
                Outcome::Inbox(offers) => Ok(CommandResult::Inbox { offers }),
                _ => unreachable!("listing the inbox answers with the inbox"),
            },
            Command::ListJobs { filter } => {
                let jobs = self
                    .snapshots()?
                    .into_iter()
                    .filter(visible)
                    .filter(|job| match filter {
                        JobFilter::All => true,
                        JobFilter::Active => !job.state.is_terminal() && job.state != S::Failed,
                        JobFilter::Failed => job.state == S::Failed,
                        JobFilter::Finished => job.state.is_terminal(),
                        JobFilter::AwaitingApproval => job.state == S::AwaitingApproval,
                    })
                    .collect();
                Ok(CommandResult::Jobs { jobs })
            }
            Command::GetJob { job_id } => self
                .snapshots()?
                .into_iter()
                .filter(visible)
                .find(|job| &job.job_id == job_id)
                .map(|job| CommandResult::Job { job })
                .ok_or_else(unknown_job),
            Command::JobDetails { job_id } => {
                if !principal.is_person()
                    && self.session.principal_of(job_id.as_str()).as_ref() != Some(principal)
                {
                    return Err(unknown_job());
                }
                let details = self
                    .session
                    .details(job_id.as_str())
                    .map_err(|_| unknown_job())?;
                let state = self.session.inner.lock().expect("desktop jobs poisoned");
                let record = state
                    .records
                    .iter()
                    .find(|record| record.id == job_id.as_str())
                    .ok_or_else(unknown_job)?;
                Ok(CommandResult::Details {
                    details: JobDetails {
                        job: wire::snapshot(record),
                        hub_transfer: record.view.hub_transfer,
                        segments: details
                            .segments
                            .into_iter()
                            .map(|segment| Segment {
                                start: segment.start,
                                end: segment.end,
                                received: segment.received,
                            })
                            .collect(),
                    },
                })
            }
            Command::InspectLink { url } => {
                if !principal.is_user() && policy::has_userinfo(url.expose()) {
                    return Err(policy::credentials_not_allowed());
                }
                let inspection = self.session.inspect_link(url.expose()).map_err(|message| {
                    let code = error_code(&message);
                    let code = if code == "internal.unknown" {
                        "input.invalid_request".to_owned()
                    } else {
                        code
                    };
                    ProtocolError::new(
                        ErrorCode::try_from(code).unwrap_or(ErrorCode::INTERNAL_UNKNOWN),
                        ErrorScope::Command,
                        message,
                    )
                })?;
                Ok(CommandResult::LinkInspection { inspection })
            }
            Command::InspectPageImage { url } => {
                let image = fetchpath_core::inspect_page_image(url.expose())
                    .map_err(|message| {
                        ProtocolError::new(
                            ErrorCode::try_from("input.invalid_request".to_owned())
                                .unwrap_or(ErrorCode::INTERNAL_UNKNOWN),
                            ErrorScope::Command,
                            message,
                        )
                    })?
                    .map(|found| fetchpath_protocol::model::PageImage {
                        url: found.url,
                        filename: found.filename,
                        title: found.title,
                        content_type: found.content_type,
                    });
                Ok(CommandResult::PageImage { image })
            }
            Command::MediaToolsStatus => {
                let status = self.session.media_tools_status().map_err(|message| {
                    ProtocolError::new(ErrorCode::INTERNAL_UNKNOWN, ErrorScope::Command, message)
                })?;
                Ok(CommandResult::MediaTools { status })
            }
            Command::InstallMediaTools => {
                let status = self.session.install_media_tools().map_err(|message| {
                    ProtocolError::new(ErrorCode::INTERNAL_UNKNOWN, ErrorScope::Command, message)
                })?;
                Ok(CommandResult::MediaTools { status })
            }
            Command::UseMediaToolsDir { directory } => {
                let status = self
                    .session
                    .use_media_tools_dir(directory)
                    .map_err(|message| {
                        ProtocolError::new(
                            ErrorCode::try_from("input.invalid_request".to_owned())
                                .unwrap_or(ErrorCode::INTERNAL_UNKNOWN),
                            ErrorScope::Command,
                            message,
                        )
                    })?;
                Ok(CommandResult::MediaTools { status })
            }
            Command::InspectMedia { url } => {
                if !principal.is_user() && policy::has_userinfo(url.expose()) {
                    return Err(policy::credentials_not_allowed());
                }
                let inspection = self
                    .session
                    .inspect_media(url.expose())
                    .map_err(|message| {
                        let code = error_code(&message);
                        let code = if code == "internal.unknown" {
                            "input.invalid_request".to_owned()
                        } else {
                            code
                        };
                        ProtocolError::new(
                            ErrorCode::try_from(code).unwrap_or(ErrorCode::INTERNAL_UNKNOWN),
                            ErrorScope::Command,
                            message,
                        )
                    })?;
                Ok(CommandResult::MediaInspection {
                    inspection: MediaInspection {
                        title: inspection.title,
                        duration_seconds: inspection.duration_seconds,
                        variants: inspection
                            .variants
                            .into_iter()
                            .map(|variant| MediaVariant {
                                id: variant.id,
                                label: variant.label,
                                kind: match variant.kind {
                                    fetchpath_media::MediaKind::Video => MediaVariantKind::Video,
                                    fetchpath_media::MediaKind::Audio => MediaVariantKind::Audio,
                                },
                                extension: variant.extension,
                                height: variant.height,
                                fps: variant.fps,
                            })
                            .collect(),
                    },
                })
            }
            // The engine host answers these (FP-104); the engine has no
            // web listener of its own.
            Command::OpenWebUi | Command::SignOutBrowsers => {
                Err(unsupported("The web UI from this engine host"))
            }
            Command::ListFolderChoices => Ok(CommandResult::FolderChoices {
                choices: self.session.folder_choices(),
            }),
            Command::QueueStats => {
                let stats = self.session.stats();
                Ok(CommandResult::QueueStats {
                    stats: QueueStats {
                        running: stats.running as u64,
                        queued: stats.queued as u64,
                        scheduled: stats.scheduled as u64,
                        paused: stats.paused as u64,
                        completed: stats.completed as u64,
                        failed: stats.failed as u64,
                        active_bytes: stats.active_bytes,
                        completed_bytes: stats.completed_bytes,
                        combined_bytes_per_second: stats.combined_bytes_per_second,
                        max_active_downloads: stats.max_active_downloads as u64,
                        awaiting_approval: stats.awaiting_approval as u64,
                    },
                })
            }
            Command::History { query, limit } => {
                let needle = query.as_deref().map(str::to_lowercase);
                let limit = limit.unwrap_or(100).clamp(1, 1_000) as usize;
                // An agent's words match a destination's folders only inside
                // its grant (unless full access is enabled), so a search
                // cannot spell out a hidden path.
                let grants = principal.agent().and_then(|agent| {
                    let access = self.session.agent_policy(agent);
                    (!access.is_full_access()).then_some(access.folders)
                });
                let searchable = |path: &str| -> String {
                    match &grants {
                        Some(folders)
                            if !policy::inside_grants(std::path::Path::new(path), folders) =>
                        {
                            std::path::Path::new(path)
                                .file_name()
                                .map(|name| name.to_string_lossy().to_lowercase())
                                .unwrap_or_default()
                        }
                        _ => path.to_lowercase(),
                    }
                };
                let jobs = self
                    .snapshots()?
                    .into_iter()
                    .filter(|job| job.state.is_terminal() || job.state == S::Failed)
                    .filter(visible)
                    .filter(|job| {
                        needle.as_deref().is_none_or(|needle| {
                            job.source_display.to_lowercase().contains(needle)
                                || job
                                    .destination
                                    .as_deref()
                                    .is_some_and(|path| searchable(path).contains(needle))
                        })
                    })
                    .take(limit)
                    .collect();
                Ok(CommandResult::Jobs { jobs })
            }
            Command::TakeLinkReviews => Ok(CommandResult::LinkReviews {
                // Only the person reaches this (policy::authorize).
                urls: self
                    .session
                    .take_link_reviews()
                    .into_iter()
                    .filter_map(|url| fetchpath_protocol::SensitiveUrl::try_from(url).ok())
                    .collect(),
            }),
            Command::GetSettings => Ok(CommandResult::Settings {
                view: wire::settings_view(
                    &self.session.settings(),
                    self.session.settings_repaired(),
                ),
            }),
            Command::BrowserCaptureStatus { capture_id } => {
                let receipt = self
                    .session
                    .browser_store
                    .as_ref()
                    .and_then(|store| store.processed_job(capture_id));
                let state = self.session.inner.lock().expect("desktop jobs poisoned");
                let disposition = match receipt.as_deref() {
                    Some("quarantined") => "resume",
                    Some("link-review") => "review",
                    None if state
                        .link_reviews
                        .iter()
                        .any(|r| r.capture_id == *capture_id) =>
                    {
                        "review"
                    }
                    None => "pending",
                    Some(id) => match state.records.iter().find(|record| record.id == id) {
                        None => "removed",
                        Some(record) => match record.view.state.as_str() {
                            "completed" => "completed",
                            "cancelled" => "cancelled",
                            "failed" if record.retry_at_ms.is_none() => {
                                let code = crate::failure_code(&record.view).unwrap_or_default();
                                if code.starts_with("integrity.")
                                    || code.starts_with("policy.")
                                    || code == "source.certificate_untrusted"
                                    || code == "source.host_key_rejected"
                                {
                                    "review"
                                } else {
                                    "resume"
                                }
                            }
                            _ => "active",
                        },
                    },
                };
                Ok(CommandResult::BrowserCaptureStatus {
                    disposition: disposition.into(),
                })
            }
            Command::TakeBrowserCaptures => {
                // Intake runs with every commit of the queue; this one is now.
                self.session.list().map_err(persistence)?;
                self.wake();
                Ok(CommandResult::CapturesTaken)
            }
            Command::ListRules => Ok(CommandResult::Rules {
                rules: self.session.rules(),
            }),
            Command::CacheStatus => self
                .session
                .cache_status()
                .map(|cache| CommandResult::Cache { cache })
                .map_err(input),
            Command::InspectRepository { url } => self
                .session
                .inspect_repository(url.expose())
                .map(|repository| CommandResult::Repository { repository })
                .map_err(input),
            Command::ShareStatus
            | Command::ConfigureSharing { .. }
            | Command::ConfigureRelay { .. }
            | Command::SetSharingEnabled { .. }
            | Command::StartShareTest
            | Command::CreateShare { .. }
            | Command::RevokeShare { .. }
            | Command::RevokeAllShares => self.query_share(principal, command),
            Command::LanStatus => self.lan(|lan| lan.status()),
            Command::SetLanSharing { enabled } => self.lan(|lan| lan.set_sharing(*enabled)),
            Command::StartPairing => self.lan(|lan| lan.start_pairing()),
            Command::CancelPairing => self.lan(|lan| {
                lan.cancel_pairing();
                lan.status()
            }),
            Command::Unpair { key } => self.lan(|lan| lan.unpair(key)),
            Command::JoinPairing {
                address,
                code,
                label,
            } => self
                .session
                .lan()
                .and_then(|lan| lan.join(address, code, label.as_deref()))
                .map(|device| CommandResult::Joined { device })
                .map_err(input),
            // An agent sees only its own access (D3), the default when the
            // person has not configured it; the person sees every agent.
            Command::GetAgentPolicies => Ok(CommandResult::AgentPolicies {
                policies: match principal.agent() {
                    None => self.session.agent_policies(),
                    Some(agent) => vec![fetchpath_protocol::principal::AgentAccess {
                        agent: agent.clone(),
                        policy: self.session.agent_policy(agent),
                    }],
                },
            }),
            Command::EngineStatus => {
                // An agent's count covers its own jobs only, and it sees neither
                // the queue's event cursor nor the connected clients: both would
                // let it watch the person's and other agents' activity (FP-067).
                let jobs: Vec<_> = self.snapshots()?.into_iter().filter(visible).collect();
                let person = principal.is_person();
                // Read before the engine state is locked; an agent is not told: the notice names a local file.
                let inbox_notice = if person { self.inbox_notice() } else { None };
                let durable = self.session.durable.lock().expect("engine state poisoned");
                Ok(CommandResult::EngineStatus {
                    status: EngineStatus {
                        engine_version: env!("CARGO_PKG_VERSION").to_owned(),
                        schema_version: SCHEMA_VERSION,
                        started_at: self.started_at,
                        connected_clients: if person {
                            durable
                                .subscribers
                                .iter()
                                .filter(|subscriber| !subscriber.is_closed())
                                .count() as u32
                        } else {
                            0
                        },
                        // Nothing runs from a newer build's queue.
                        active_jobs: if self.session.read_only().is_some() {
                            0
                        } else {
                            jobs.iter()
                                .filter(|job| !job.state.is_terminal() && job.state != S::Failed)
                                .count() as u32
                        },
                        queue_cursor: if person { durable.engine.cursor } else { 0 },
                        queue_read_only: self.read_only_error(),
                        inbox_notice,
                        instance: self.instance(),
                    },
                })
            }
            _ => Err(ProtocolError::malformed("not a query")),
        }
    }

    /// Opens an event stream. The replay, or the snapshot boundary when the
    /// events were compacted, is computed and the subscriber registered under
    /// the queue lock, so no event can fall between them (contract §8).
    pub fn subscribe(&self, envelope: &CommandEnvelope) -> Result<Subscription, ProtocolError> {
        self.subscribe_as(&Principal::User, envelope)
    }

    /// Opens an event stream for `principal`. An agent may follow only a
    /// job it created; the queue-wide stream is the person's.
    pub fn subscribe_as(
        &self,
        principal: &Principal,
        envelope: &CommandEnvelope,
    ) -> Result<Subscription, ProtocolError> {
        if envelope.schema_version != SCHEMA_VERSION {
            return Err(ProtocolError::unsupported_version(envelope.schema_version));
        }
        self.check_instance(envelope)?;
        policy::authorize(principal, &envelope.payload)?;
        if let Command::SubscribeJob { job_id, .. } = &envelope.payload
            && !principal.is_person()
            && self.session.principal_of(job_id.as_str()).as_ref() != Some(principal)
        {
            return Err(unknown_job());
        }
        // Commit anything pending so positions describe the current state.
        self.session.list().map_err(persistence)?;
        let state = self.session.inner.lock().expect("desktop jobs poisoned");
        let mut durable = self.session.durable.lock().expect("engine state poisoned");
        let (subscriber, start, replay) = match &envelope.payload {
            Command::SubscribeJob { job_id, after_seq } => {
                // Only what is on disk is replayed or counted; anything
                // derived but not yet written arrives live once it is.
                let retained: Vec<&JobEvent> = durable
                    .committed_events()
                    .filter(|event| &event.job_id == job_id && event.seq > *after_seq)
                    .collect();
                let first_pending = durable
                    .uncommitted_events()
                    .filter(|event| &event.job_id == job_id)
                    .map(|event| event.seq)
                    .min();
                let contiguous = retained
                    .first()
                    .is_some_and(|event| event.seq == after_seq + 1);
                let record = state
                    .records
                    .iter()
                    .find(|record| record.id == job_id.as_str());
                let last = match first_pending {
                    Some(seq) => Some(seq - 1),
                    None => record
                        .map(|record| record.durable.last_seq)
                        .or_else(|| retained.last().map(|event| event.seq)),
                };
                let Some(last) = last else {
                    return Err(unknown_job());
                };
                let subscriber =
                    Arc::new(Subscriber::new(Some(job_id.as_str().to_owned()), principal));
                if *after_seq == last || (*after_seq < last && contiguous) {
                    let replay: Vec<JobEvent> = retained.into_iter().cloned().collect();
                    let start = CommandResult::Subscribed {
                        position: StreamPosition::Job {
                            job_id: job_id.clone(),
                            after_seq: *after_seq,
                        },
                    };
                    (subscriber, start, replay)
                } else {
                    let start = CommandResult::SnapshotBoundary {
                        jobs: record.map(wire::snapshot).into_iter().collect(),
                        position: StreamPosition::Job {
                            job_id: job_id.clone(),
                            after_seq: last,
                        },
                    };
                    (subscriber, start, Vec::new())
                }
            }
            Command::SubscribeQueue { after_cursor } => {
                let last = durable
                    .uncommitted_events()
                    .map(|event| event.cursor - 1)
                    .min()
                    .unwrap_or(durable.engine.cursor);
                let retained: Vec<JobEvent> = durable
                    .committed_events()
                    .filter(|event| event.cursor > *after_cursor)
                    .cloned()
                    .collect();
                let contiguous = retained
                    .first()
                    .is_some_and(|event| event.cursor == after_cursor + 1);
                let subscriber = Arc::new(Subscriber::new(None, principal));
                if *after_cursor == last || (*after_cursor < last && contiguous) {
                    let start = CommandResult::Subscribed {
                        position: StreamPosition::Queue {
                            after_cursor: *after_cursor,
                        },
                    };
                    (subscriber, start, retained)
                } else {
                    let start = CommandResult::SnapshotBoundary {
                        jobs: state.records.iter().rev().map(wire::snapshot).collect(),
                        position: StreamPosition::Queue { after_cursor: last },
                    };
                    (subscriber, start, Vec::new())
                }
            }
            _ => {
                return Err(ProtocolError::malformed(
                    "subscribe takes SubscribeJob or SubscribeQueue",
                ));
            }
        };
        for event in &replay {
            subscriber.offer_event(event);
        }
        durable.subscribers.push(Arc::clone(&subscriber));
        drop(durable);
        drop(state);
        Ok(Subscription {
            start,
            events: Box::new(SubscriberStream { subscriber }),
        })
    }

    /// Reconciles the queue and commits resulting events, serialized with
    /// ledgered commands. Never waits on a subscriber.
    pub fn reconcile(&self) {
        let _serial = self.commands.lock().unwrap_or_else(|p| p.into_inner());
        self.session.expire_approvals();
        self.session.requeue_space_stopped();
        let _ = self.session.list();
    }

    /// Waits for a command or transfer wakeup, with the timer as fallback.
    /// Wakeups remain pending when no driver is waiting, and coalesce.
    pub fn wait_for_work(&self, timeout: Duration) -> bool {
        self.session.wake.wait(timeout)
    }

    /// Wakes a waiting driver, including when its host is stopping.
    pub fn wake(&self) {
        self.session.wake.notify();
    }

    /// Timer fallback: reconcile and offer a progress sample per running job.
    pub fn tick(&self) {
        self.reconcile();
        self.expire_offers();
        self.sweep_shares();
        let state = self.session.inner.lock().expect("desktop jobs poisoned");
        let mut durable = self.session.durable.lock().expect("engine state poisoned");
        durable
            .subscribers
            .retain(|subscriber| !subscriber.is_closed());
        // Nothing moves in a newer build's queue, whatever it saved as running.
        if durable.subscribers.is_empty() || self.session.read_only().is_some() {
            return;
        }
        let occurred_at = Timestamp::now();
        for record in state
            .records
            .iter()
            .filter(|record| record.view.state == "running")
        {
            let Ok(job_id) = JobId::try_from(record.id.as_str()) else {
                continue;
            };
            let sample = ProgressSample {
                schema_version: SCHEMA_VERSION,
                job_id,
                sample_cursor: self.sample_cursor.fetch_add(1, Ordering::SeqCst) + 1,
                job_revision: record.durable.job_revision,
                occurred_at,
                kind: ProgressKind::ProgressSampled,
                public_payload: wire::progress(&record.view),
                correlation: Default::default(),
            };
            for subscriber in &durable.subscribers {
                subscriber.offer_progress(&sample);
            }
        }
    }
}

/// One subscriber's pending items. Durable events queue up to a bound;
/// progress keeps only the latest sample per job.
pub(crate) struct Subscriber {
    job: Option<String>,
    queue: Mutex<Pending>,
    ready: Condvar,
    /// For an agent: event and sample cursors count this stream's own items,
    /// since the engine's would show everyone else's activity (FP-067).
    own_count: Option<(AtomicU64, AtomicU64)>,
}

#[derive(Default)]
struct Pending {
    events: VecDeque<JobEvent>,
    progress: HashMap<String, ProgressSample>,
    progress_order: VecDeque<String>,
    closed: Option<ProtocolError>,
    finished: bool,
}

impl Subscriber {
    fn new(job: Option<String>, principal: &Principal) -> Self {
        Self {
            job,
            queue: Mutex::new(Pending::default()),
            ready: Condvar::new(),
            own_count: (!principal.is_person()).then(|| (AtomicU64::new(0), AtomicU64::new(0))),
        }
    }

    fn wants(&self, job_id: &JobId) -> bool {
        self.job.as_deref().is_none_or(|job| job == job_id.as_str())
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Pending> {
        self.queue
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub(crate) fn is_closed(&self) -> bool {
        let pending = self.lock();
        pending.finished || pending.closed.is_some()
    }

    pub(crate) fn offer_event(&self, event: &JobEvent) {
        if !self.wants(&event.job_id) {
            return;
        }
        let mut pending = self.lock();
        if pending.finished || pending.closed.is_some() {
            return;
        }
        if pending.events.len() >= MAX_PENDING_EVENTS {
            // Too far behind to keep: close it so it resubscribes from its
            // last position, and free what it held.
            pending.events.clear();
            pending.progress.clear();
            pending.progress_order.clear();
            pending.closed = Some(
                error(
                    "resource.subscriber_lagging",
                    ErrorScope::Connection,
                    "This event stream fell too far behind. Subscribe again from the last event seen.",
                )
                .with_action(Action::RefreshClient),
            );
        } else {
            let mut event = event.clone();
            if let Some((events, _)) = &self.own_count {
                event.cursor = events.fetch_add(1, Ordering::SeqCst) + 1;
            }
            pending.events.push_back(event);
        }
        drop(pending);
        self.ready.notify_all();
    }

    fn offer_progress(&self, sample: &ProgressSample) {
        if !self.wants(&sample.job_id) {
            return;
        }
        let mut pending = self.lock();
        if pending.finished || pending.closed.is_some() {
            return;
        }
        let key = sample.job_id.as_str().to_owned();
        let mut sample = sample.clone();
        if let Some((_, samples)) = &self.own_count {
            sample.sample_cursor = samples.fetch_add(1, Ordering::SeqCst) + 1;
        }
        if pending.progress.insert(key.clone(), sample).is_none() {
            pending.progress_order.push_back(key);
        }
        drop(pending);
        self.ready.notify_all();
    }
}

struct SubscriberStream {
    subscriber: Arc<Subscriber>,
}

impl EventStream for SubscriberStream {
    fn next_item(&mut self, timeout: Duration) -> Result<Option<StreamItem>, ProtocolError> {
        let deadline = Instant::now() + timeout;
        let mut pending = self.subscriber.lock();
        loop {
            // Durable events first, in order; then the latest sample per job.
            if let Some(event) = pending.events.pop_front() {
                return Ok(Some(StreamItem::Event(event)));
            }
            if let Some(key) = pending.progress_order.pop_front()
                && let Some(sample) = pending.progress.remove(&key)
            {
                return Ok(Some(StreamItem::Progress(sample)));
            }
            if let Some(failure) = pending.closed.clone() {
                return Err(failure);
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Ok(None);
            }
            pending = self
                .subscriber
                .ready
                .wait_timeout(pending, left)
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .0;
        }
    }
}

impl Drop for SubscriberStream {
    fn drop(&mut self) {
        self.subscriber.lock().finished = true;
    }
}

/// `EngineClient` for a session in the same process: for tests, and for
/// clients developed before the pipe (FP-052) carries them to the engine.
pub struct InProcessClient {
    engine: Arc<Engine>,
    principal: Principal,
    stop: Arc<AtomicBool>,
    ticker: Option<JoinHandle<()>>,
}

impl InProcessClient {
    /// A client whose engine reconciles on command/transfer wakeups and
    /// samples progress every [`TICK_INTERVAL`], also its timer fallback.
    pub fn new(engine: Arc<Engine>) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let ticker = {
            let engine = Arc::clone(&engine);
            let stop = Arc::clone(&stop);
            std::thread::spawn(move || {
                let mut sampled = Instant::now();
                engine.tick();
                while !stop.load(Ordering::SeqCst) {
                    engine.wait_for_work(TICK_INTERVAL.saturating_sub(sampled.elapsed()));
                    if stop.load(Ordering::SeqCst) {
                        break;
                    }
                    if sampled.elapsed() >= TICK_INTERVAL {
                        engine.tick();
                        sampled = Instant::now();
                    } else {
                        engine.reconcile();
                    }
                }
            })
        };
        Self {
            engine,
            principal: Principal::User,
            stop,
            ticker: Some(ticker),
        }
    }

    /// A client with no background ticking; the caller ticks.
    pub fn manual(engine: Arc<Engine>) -> Self {
        Self {
            engine,
            principal: Principal::User,
            stop: Arc::new(AtomicBool::new(true)),
            ticker: None,
        }
    }

    /// Acts for `principal`, as a pipe connection that declared it would.
    pub fn with_principal(mut self, principal: Principal) -> Self {
        self.principal = principal;
        self
    }

    pub fn engine(&self) -> &Arc<Engine> {
        &self.engine
    }
}

impl Drop for InProcessClient {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        self.engine.wake();
        if let Some(ticker) = self.ticker.take() {
            let _ = ticker.join();
        }
    }
}

impl EngineClient for InProcessClient {
    fn execute(&self, envelope: &CommandEnvelope) -> Result<CommandResult, ProtocolError> {
        self.engine.execute_as(&self.principal, envelope)
    }

    fn subscribe(&self, envelope: &CommandEnvelope) -> Result<Subscription, ProtocolError> {
        self.engine.subscribe_as(&self.principal, envelope)
    }
}
