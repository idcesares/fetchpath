//! Job submission, media/link inspection, smart rules, and folder choices.

use super::*;

impl Session {
    pub fn enqueue(&self, drafts: Vec<JobDraft>) -> Result<Vec<JobSnapshot>, String> {
        self.enqueue_for(drafts, &Origin::default())
    }

    pub(crate) fn enqueue_for(
        &self,
        drafts: Vec<JobDraft>,
        origin: &Origin,
    ) -> Result<Vec<JobSnapshot>, String> {
        if drafts.is_empty() {
            return Err("Add at least one download address.".into());
        }
        if drafts.len() > 100 {
            return Err("A batch can contain at most 100 downloads.".into());
        }
        // A checksum describes exactly one file.
        if drafts.len() > 1
            && drafts
                .iter()
                .any(|draft| has_checksum(draft.checksum.as_deref()))
        {
            return Err(
                "A checksum describes one file. Add links with a checksum one at a time.".into(),
            );
        }
        // Every link is checked before any is queued, so a batch that fails
        // on one link queues none of them (finding F4).
        let mut destinations = HashSet::new();
        let mut batch_directory: Option<PathBuf> = None;
        let mut accepted = Vec::with_capacity(drafts.len());
        for draft in drafts {
            let url = validated_source(&draft.url)?;
            let destination = validated_destination(&draft.destination)?;
            let directory = destination
                .parent()
                .ok_or_else(|| "Choose a destination folder for this download.".to_string())?
                .to_path_buf();
            match batch_directory.as_ref() {
                None => batch_directory = Some(directory),
                Some(expected) if expected == &directory => {}
                Some(_) => {
                    return Err(
                        "Every download in one batch has to be saved in the same folder.".into(),
                    );
                }
            }
            if !destinations.insert(destination.clone()) {
                return Err(format!(
                    "The batch contains the destination {} more than once.",
                    destination.display()
                ));
            }
            let checksum = match draft.checksum.as_deref() {
                Some(text) => checked_checksum(text)?,
                None => None,
            };
            accepted.push((url, destination, draft.not_before_ms, checksum));
        }

        let mut state = self.inner.lock().expect("desktop jobs poisoned");
        self.reconcile_locked(&mut state);
        let mut created_ids = Vec::with_capacity(accepted.len());
        for (url, destination, not_before_ms, checksum) in accepted {
            let mut record = QueueRecord::new_checked(url, destination, not_before_ms, checksum);
            record.apply(origin);
            created_ids.push(record.id.clone());
            state.records.push(record);
        }
        self.reconcile_locked(&mut state);
        self.save_locked(&mut state)?;
        Ok(state
            .records
            .iter()
            .filter(|record| created_ids.contains(&record.id))
            .map(|record| record.view.clone())
            .collect())
    }

    /// Registers explicit FTP, FTPS, or SFTP transport credentials and trust
    /// settings in the sealed credential store and returns an opaque
    /// `CredentialRef` for use with `JobInput::CredentialRef` (FP-154).
    ///
    /// Credentials are validated eagerly (refusing embedded URL userinfo,
    /// missing SFTP `known_hosts`, or invalid protocol/auth combinations) and
    /// are never persisted in plaintext or logged.
    pub fn register_compatibility_credential(
        &self,
        url: &str,
        context: CompatibilityContext,
    ) -> Result<fetchpath_protocol::CredentialRef, String> {
        let url = validated_compatibility_source(url)?;
        if matches!(
            &context.authentication,
            Some(Authentication::SshKey { private_key, .. }) if !private_key.is_absolute()
        ) || context
            .ssh_known_hosts
            .as_ref()
            .is_some_and(|path| !path.is_absolute())
        {
            return Err("SFTP private key and known_hosts paths must be absolute.".into());
        }
        fetchpath_core::validate_compatibility_request(&url, &context)
            .map_err(|error| error.to_string())?;
        let mut state = self.inner.lock().expect("desktop jobs poisoned");
        if state.unbound_compatibility_credentials.len() >= MAX_UNBOUND_COMPATIBILITY_CREDENTIALS {
            return Err(
                "There are already 32 unused compatibility credentials. Use or forget one before registering another."
                    .into(),
            );
        }
        let id = self.compat_store.store(url, &context)?;
        state.unbound_compatibility_credentials.insert(id.clone());
        fetchpath_protocol::CredentialRef::try_from(id)
    }

    pub(crate) fn forget_compatibility_credential(
        &self,
        credential_ref: &str,
    ) -> Result<(), &'static str> {
        let mut state = self.inner.lock().expect("desktop jobs poisoned");
        if state
            .records
            .iter()
            .any(|record| record.credential_ref.as_deref() == Some(credential_ref))
        {
            return Err("This credential belongs to a download. Remove the download to forget it.");
        }
        self.compat_store
            .remove(credential_ref)
            .map_err(|_| "The compatibility credential could not be removed.")?;
        state
            .unbound_compatibility_credentials
            .remove(credential_ref);
        Ok(())
    }

    /// Enqueues a file download backed by an opaque sealed `CredentialRef`
    /// (compatibility FTP/FTPS/SFTP credentials or a browser capture secret).
    pub(crate) fn enqueue_credential_ref_for(
        &self,
        credential_ref: &str,
        destination: &str,
        not_before_ms: Option<u64>,
        checksum: Option<String>,
        origin: &Origin,
    ) -> Result<JobSnapshot, String> {
        let mut state = self.inner.lock().expect("desktop jobs poisoned");
        let (url, context) = if let Ok((url, compat)) = self.compat_store.load(credential_ref) {
            let url = validated_compatibility_source(&url)?;
            fetchpath_core::validate_compatibility_request(&url, &compat)
                .map_err(|err| err.to_string())?;
            (
                url,
                RequestContext::default()
                    .with_compatibility(compat)
                    .with_credential_id(credential_ref.to_owned()),
            )
        } else if let Some(secret) = self
            .browser_store
            .as_ref()
            .and_then(|store| store.load_secret(credential_ref).ok())
        {
            let url = validated_source(&secret.url)?;
            let ctx = RequestContext::new(secret.cookie_lines, secret.referer)
                .map_err(|_| "The stored browser context could not be read.".to_string())?;
            (url, ctx)
        } else {
            return Err("The stored credential reference is missing or cannot be unlocked.".into());
        };
        let destination = validated_destination(destination)?;
        let checksum = match checksum.as_deref() {
            Some(text) => checked_checksum(text)?,
            None => None,
        };
        let mut record = QueueRecord::new_with_context(
            url,
            destination,
            not_before_ms,
            Some(credential_ref.to_owned()),
            context,
            checksum,
        );
        record.apply(origin);
        let id = record.id.clone();
        if state
            .records
            .iter()
            .any(|existing| existing.credential_ref.as_deref() == Some(credential_ref))
        {
            return Err(
                "That credential reference is already bound to another download. Register a fresh credential reference for each job."
                    .into(),
            );
        }
        self.reconcile_locked(&mut state);
        state.records.push(record);
        state
            .unbound_compatibility_credentials
            .remove(credential_ref);
        self.reconcile_locked(&mut state);
        self.save_locked(&mut state)?;
        Ok(find_record(&state, &id)?.view.clone())
    }

    /// Enqueues a multi-source / Metalink file download backed by concurrent
    /// extent striping (FP-153).
    pub(crate) fn enqueue_multi_source_for(
        &self,
        draft: MultiSourceDraft,
        origin: &Origin,
    ) -> Result<JobSnapshot, String> {
        if draft.mirrors.is_empty() {
            return Err("Add at least one mirror address.".into());
        }
        if draft.mirrors.len() > fetchpath_core::MAX_MIRRORS {
            return Err(format!(
                "A multi-source download supports at most {} mirrors.",
                fetchpath_core::MAX_MIRRORS
            ));
        }
        let mut mirrors = Vec::with_capacity(draft.mirrors.len());
        for mirror in draft.mirrors {
            let url = validated_source(&mirror.url)?;
            mirrors.push(PersistedMirror {
                url,
                priority: mirror.priority,
                location: mirror.location,
            });
        }
        let destination = validated_destination(&draft.destination)?;
        let checksum = match draft.checksum.as_deref() {
            Some(text) => checked_checksum(text)?,
            None => None,
        };
        let piece_sha256s = draft
            .piece_sha256s
            .into_iter()
            .map(|digest| {
                normalize_sha256(&digest).ok_or_else(|| {
                    "Each piece checksum must be a 64-character SHA-256 hex digest.".to_string()
                })
            })
            .collect::<Result<Vec<_>, _>>()?;
        let spec = MultiSourceSpec {
            mirrors,
            expected_bytes: draft.expected_bytes,
            piece_length: draft.piece_length,
            piece_sha256s,
        };
        let mut record =
            QueueRecord::new_multi_source(spec, destination, draft.not_before_ms, checksum)?;
        record.apply(origin);
        let id = record.id.clone();
        let mut state = self.inner.lock().expect("desktop jobs poisoned");
        self.reconcile_locked(&mut state);
        state.records.push(record);
        self.reconcile_locked(&mut state);
        self.save_locked(&mut state)?;
        Ok(find_record(&state, &id)?.view.clone())
    }

    /// Parses a local Metalink 4 (`.meta4` / `.metalink`) file under bounded
    /// XML limits and enqueues the selected entry for concurrent striping (FP-153).
    pub(crate) fn enqueue_metalink_file_for(
        &self,
        source: &Path,
        destination: &str,
        file_index: Option<usize>,
        not_before_ms: Option<u64>,
        checksum_override: Option<String>,
        origin: &Origin,
    ) -> Result<JobSnapshot, String> {
        if !source.is_absolute() {
            return Err("Choose a Metalink file by its full path.".into());
        }
        let limits = fetchpath_core::ParseLimits::default();
        let attributes =
            fs::symlink_metadata(source).map_err(|_| "That Metalink file could not be read.")?;
        let valid_ext = source
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| {
                let lower = name.to_ascii_lowercase();
                lower.ends_with(".meta4") || lower.ends_with(".metalink")
            });
        if !attributes.file_type().is_file()
            || attributes.len() > limits.max_bytes as u64
            || !valid_ext
        {
            return Err("Choose a regular .meta4 or .metalink file of at most 4 MiB.".into());
        }
        let bytes = fs::read(source).map_err(|_| "That Metalink file could not be read.")?;
        if bytes.len() > limits.max_bytes {
            return Err("Choose a Metalink file of at most 4 MiB.".into());
        }
        let document = fetchpath_core::parse_metalink(&bytes).map_err(|error| error.to_string())?;
        if document.files.is_empty() {
            return Err("metalink.malformed: Metalink document contains no files.".into());
        }
        let index = file_index.unwrap_or(0);
        let entry = document.files.get(index).ok_or_else(|| {
            format!(
                "metalink.invalid_file_index: file_index {index} is out of range ({} file(s) in document).",
                document.files.len()
            )
        })?;
        let mut mirrors = Vec::new();
        for candidate in entry.mirrors_by_priority() {
            if mirrors.len() >= fetchpath_core::MAX_MIRRORS {
                break;
            }
            if let Ok(valid_url) = validated_source(&candidate.url) {
                mirrors.push(PersistedMirror {
                    url: valid_url,
                    priority: candidate.priority.unwrap_or(100),
                    location: candidate.location.clone(),
                });
            }
        }
        if mirrors.is_empty() {
            return Err(
                "metalink.no_usable_mirrors: Metalink entry has no supported HTTP or HTTPS mirrors."
                    .into(),
            );
        }
        let override_sha = match checksum_override.as_deref() {
            Some(text) => checked_checksum(text)?,
            None => None,
        };
        let meta_sha = entry.expected_sha256().map(str::to_owned);
        let checksum = match (override_sha, meta_sha) {
            (Some(supplied), Some(declared)) if supplied != declared => {
                return Err(
                    "integrity.checksum_conflict: supplied SHA-256 does not match the Metalink file's SHA-256."
                        .into(),
                );
            }
            (Some(supplied), _) => Some(supplied),
            (None, declared) => declared,
        };
        let (piece_length, piece_sha256s) = match entry.pieces.as_ref() {
            Some(pieces) => {
                let mut hashes = Vec::with_capacity(pieces.piece_count());
                for idx in 0..pieces.piece_count() {
                    if let Some(digest) = pieces.piece_hash(idx) {
                        let mut hex = String::with_capacity(64);
                        for byte in digest {
                            use std::fmt::Write as _;
                            let _ = write!(&mut hex, "{byte:02x}");
                        }
                        hashes.push(hex);
                    }
                }
                (Some(pieces.piece_length()), hashes)
            }
            None => (None, Vec::new()),
        };
        self.enqueue_multi_source_for(
            MultiSourceDraft {
                mirrors,
                destination: destination.to_owned(),
                not_before_ms,
                checksum,
                expected_bytes: entry.size,
                piece_length,
                piece_sha256s,
            },
            origin,
        )
    }

    pub fn inspect_media(&self, source: &str) -> Result<MediaInspection, String> {
        let tools = self
            .media_tools()
            .ok_or_else(|| TOOLS_MISSING.to_string())?;
        let source = validated_source(source)?;
        tools.inspect(&source).map_err(|error| error.to_string())
    }

    /// Whether a link is a file, a media page or a web page, and what its
    /// server says about it. Known media sites are recognized without a
    /// request; anything else is asked for its headers.
    pub fn inspect_link(
        &self,
        source: &str,
    ) -> Result<fetchpath_protocol::model::LinkInspection, String> {
        use fetchpath_protocol::model::{LinkInspection, LinkKind};
        let source = validated_source(source)?;
        if is_media_page(&source) {
            return Ok(LinkInspection {
                kind: LinkKind::MediaPage,
                file_name: None,
                content_type: None,
                size_bytes: None,
                resumable: false,
                rules: Some(self.decide_rules(&source, None, None)),
            });
        }
        let facts = fetchpath_core::inspect_link(&source)?;
        if let Some(size) = facts.size {
            let mut sizes = self.inspected_sizes.lock().expect("sizes poisoned");
            sizes.retain(|(url, _)| *url != source);
            if sizes.len() == REMEMBERED_SIZES {
                sizes.pop_front();
            }
            sizes.push_back((source.clone(), size));
        }
        let rules = self.decide_rules(&source, facts.file_name.as_deref(), facts.size);
        Ok(LinkInspection {
            kind: if facts.is_web_page() {
                LinkKind::WebPage
            } else {
                LinkKind::File
            },
            file_name: facts.file_name,
            content_type: facts.content_type,
            size_bytes: facts.size,
            resumable: facts.resumable,
            rules: Some(rules),
        })
    }

    /// Which rule decides for a link, and why.
    pub fn decide_rules(
        &self,
        url: &str,
        file_name: Option<&str>,
        size: Option<u64>,
    ) -> fetchpath_protocol::model::RulesVerdict {
        let rules = self
            .settings
            .lock()
            .expect("settings poisoned")
            .rules
            .clone();
        rules::decide(&rules, &rules::Facts::new(url, file_name, size))
    }

    /// The size an inspection found for this exact link, if one did lately.
    pub(super) fn inspected_size(&self, url: &str) -> Option<u64> {
        self.inspected_sizes
            .lock()
            .expect("sizes poisoned")
            .iter()
            .find(|(seen, _)| seen == url)
            .map(|(_, size)| *size)
    }

    /// Applies the rules to a new job before it is queued, for every
    /// principal: a `destination` that is only a file name goes into the
    /// matching rule's folder, or the default folder; a rule may require a
    /// checksum of a file download. Returns the full destination.
    pub fn apply_rules(
        &self,
        url: &str,
        destination: &str,
        checksum: Option<&str>,
        media: bool,
    ) -> Result<String, String> {
        let path = Path::new(destination.trim());
        let bare = path.components().count() == 1
            && matches!(path.components().next(), Some(Component::Normal(_)));
        let name = path.file_name().and_then(|name| name.to_str());
        let verdict = self.decide_rules(url, name, self.inspected_size(url));
        let matched = verdict.matched.as_ref();
        if let Some(rule) = matched
            && rule.spec.then.require_checksum
            && !media
            && !has_checksum(checksum)
        {
            return Err(format!(
                "integrity.checksum_required: {} requires a SHA-256 for this download. \
                 Add the checksum and try again.",
                rules::label(rule)
            ));
        }
        if !bare {
            return Ok(destination.to_owned());
        }
        let folder = matched
            .and_then(|rule| rule.spec.then.folder.clone())
            .map(PathBuf::from)
            .or_else(|| self.default_folder())
            .ok_or_else(|| "Choose a full destination path, including its drive.".to_owned())?;
        Ok(folder.join(path).display().to_string())
    }

    /// The destination of a new torrent after the person's rules, for every
    /// principal. A full path stays as it is. A bare folder name goes into the
    /// matching rule's folder or the default folder, like a file name does. An
    /// empty one means the engine names the folder from the torrent: the
    /// returned path is then the root and the flag is set. A checksum rule does
    /// not apply, since a torrent verifies itself against its metadata.
    pub fn resolve_torrent_destination(
        &self,
        source: Option<&str>,
        destination: &str,
    ) -> Result<(String, bool), String> {
        let trimmed = destination.trim();
        let path = Path::new(trimmed);
        let bare = path.components().count() == 1
            && matches!(path.components().next(), Some(Component::Normal(_)));
        if !trimmed.is_empty() && !bare {
            return Ok((destination.to_owned(), false));
        }
        let verdict = self.decide_rules(source.unwrap_or(""), None, None);
        let root = verdict
            .matched
            .and_then(|rule| rule.spec.then.folder)
            .map(PathBuf::from)
            .or_else(|| self.default_folder())
            .ok_or_else(|| "Choose a folder for this torrent.".to_owned())?;
        if trimmed.is_empty() {
            Ok((root.display().to_string(), true))
        } else {
            Ok((root.join(path).display().to_string(), false))
        }
    }

    /// Where a download goes when nothing else says: the setting, or the
    /// Downloads folder this engine was started with.
    pub fn default_folder(&self) -> Option<PathBuf> {
        self.settings
            .lock()
            .expect("settings poisoned")
            .default_destination_dir
            .clone()
            .map(PathBuf::from)
            .or_else(|| self.browser_download_dir.clone())
    }

    /// Where a signed-in device may save (contract D6): the default folder
    /// first, then each rule's folder once, labelled by the folder's name.
    pub fn folder_choices(&self) -> Vec<fetchpath_protocol::model::FolderChoice> {
        let mut choices: Vec<fetchpath_protocol::model::FolderChoice> = Vec::new();
        let folders = self.default_folder().into_iter().chain(
            self.rules()
                .into_iter()
                .filter_map(|rule| rule.spec.then.folder.map(PathBuf::from)),
        );
        for folder in folders {
            let path = folder.display().to_string();
            if choices.iter().any(|choice| choice.path == path) {
                continue;
            }
            let label = folder
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or(&path)
                .to_owned();
            choices.push(fetchpath_protocol::model::FolderChoice { label, path });
        }
        choices
    }

    pub fn rules(&self) -> Vec<fetchpath_protocol::model::Rule> {
        self.settings
            .lock()
            .expect("settings poisoned")
            .rules
            .clone()
    }

    /// Adds a rule last, or at `position` from 1, and saves it.
    pub fn add_rule(
        &self,
        spec: fetchpath_protocol::model::RuleSpec,
        position: Option<u32>,
    ) -> Result<Vec<fetchpath_protocol::model::Rule>, String> {
        let spec = rules::validate(spec)?;
        let mut next = self.settings();
        if next.rules.len() >= rules::MAX_RULES {
            return Err(format!("There can be at most {} rules.", rules::MAX_RULES));
        }
        let id = next.rules.iter().map(|rule| rule.id).max().unwrap_or(0) + 1;
        let at = position
            .map(|position| (position.max(1) as usize - 1).min(next.rules.len()))
            .unwrap_or(next.rules.len());
        next.rules
            .insert(at, fetchpath_protocol::model::Rule { id, spec });
        Ok(self.update_settings(next)?.rules)
    }

    pub fn remove_rule(&self, id: u32) -> Result<Vec<fetchpath_protocol::model::Rule>, String> {
        let mut next = self.settings();
        let before = next.rules.len();
        next.rules.retain(|rule| rule.id != id);
        if next.rules.len() == before {
            return Err(format!("There is no rule {id}."));
        }
        Ok(self.update_settings(next)?.rules)
    }

    pub fn enqueue_media(&self, draft: MediaDraft) -> Result<JobSnapshot, String> {
        self.enqueue_media_for(draft, &Origin::default())
    }

    pub(crate) fn enqueue_torrent_for(
        &self,
        draft: TorrentDraft,
        origin: &Origin,
    ) -> Result<JobSnapshot, String> {
        let source = validated_torrent_source(&draft.source)?;
        let destination = validated_torrent_destination(&draft.destination, draft.auto)?;
        if !draft.policy.discover_peers {
            return Err(
                "policy.discovery_off: a torrent cannot find peers without discovery.".into(),
            );
        }
        let mut record = QueueRecord::new_torrent(
            source,
            destination,
            draft.auto,
            draft.not_before_ms,
            draft.policy,
        );
        record.apply(origin);
        let id = record.id.clone();
        let mut state = self.inner.lock().expect("desktop jobs poisoned");
        self.reconcile_locked(&mut state);
        state.records.push(record);
        self.reconcile_locked(&mut state);
        self.save_locked(&mut state)?;
        Ok(find_record(&state, &id)?.view.clone())
    }

    pub(crate) fn enqueue_torrent_file_for(
        &self,
        source: &Path,
        destination: &str,
        auto: bool,
        not_before_ms: Option<u64>,
        policy: TorrentPolicy,
        origin: &Origin,
    ) -> Result<JobSnapshot, String> {
        if !policy.discover_peers {
            return Err(
                "policy.discovery_off: a torrent cannot find peers without discovery.".into(),
            );
        }
        if !source.is_absolute() {
            return Err("Choose a .torrent file by its full path.".into());
        }
        let state_path = self
            .state_path
            .as_ref()
            .ok_or("Local torrents need a saved engine queue.")?;
        let attributes =
            fs::symlink_metadata(source).map_err(|_| "That .torrent file could not be read.")?;
        if !attributes.file_type().is_file()
            || attributes.len() > MAX_TORRENT_METADATA_BYTES
            || !source
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.to_ascii_lowercase().ends_with(".torrent"))
        {
            return Err("Choose a regular .torrent file of at most 4 MiB.".into());
        }
        let bytes = fs::read(source).map_err(|_| "That .torrent file could not be read.")?;
        if bytes.len() as u64 > MAX_TORRENT_METADATA_BYTES {
            return Err("Choose a .torrent file of at most 4 MiB.".into());
        }
        use sha2::{Digest, Sha256};
        let hash = format!("{:x}", Sha256::digest(&bytes));
        let destination = validated_torrent_destination(destination, auto)?;
        let source_name = source.file_name().unwrap().to_string_lossy().into_owned();
        let synthetic_source = format!("local-torrent:{hash}");
        let mut record = QueueRecord::new_torrent(
            synthetic_source.clone(),
            destination,
            auto,
            not_before_ms,
            policy,
        );
        record.display_url = source_name.clone();
        record.view.source = source_name;
        record.restart_url = Some(synthetic_source.clone());
        let snapshot = torrent_metadata_path(state_path, &record.id)
            .ok_or("The torrent metadata path could not be made.")?;
        let mut state = self.inner.lock().expect("desktop jobs poisoned");
        self.reconcile_locked(&mut state);
        fs::create_dir_all(snapshot.parent().unwrap()).map_err(|error| error.to_string())?;
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&snapshot)
            .map_err(|error| format!("Could not save torrent metadata: {error}"))?;
        if let Err(error) = file.write_all(&bytes).and_then(|_| file.sync_all()) {
            drop(file);
            let _ = fs::remove_file(&snapshot);
            return Err(format!("Could not save torrent metadata: {error}"));
        }
        drop(file);
        record.torrent_metadata_sha256 = Some(hash);
        record.torrent_metadata_path = Some(snapshot);
        if !record.destination_taken() {
            record.job = Some(torrent_job(&record, synthetic_source, policy));
        }
        record.apply(origin);
        let id = record.id.clone();
        state.records.push(record);
        self.reconcile_locked(&mut state);
        self.save_locked(&mut state)?;
        Ok(find_record(&state, &id)?.view.clone())
    }

    pub(crate) fn enqueue_media_for(
        &self,
        draft: MediaDraft,
        origin: &Origin,
    ) -> Result<JobSnapshot, String> {
        let tools = self
            .media_tools()
            .ok_or_else(|| TOOLS_MISSING.to_string())?;
        let url = validated_source(&draft.url)?;
        let destination = validated_destination(&draft.destination)?;
        if draft.variant_id.len() > 512 || draft.quality_label.len() > 512 {
            return Err(
                "That quality selection could not be read. Inspect the source again.".into(),
            );
        }
        let inspection = tools.inspect(&url).map_err(|error| error.to_string())?;
        let selected = inspection
            .variants
            .iter()
            .find(|variant| variant.id == draft.variant_id)
            .ok_or_else(|| {
                "That quality is no longer available. Inspect the source again.".to_string()
            })?;
        if selected.label != draft.quality_label {
            return Err("That quality changed. Inspect the source again.".into());
        }
        let mut record = QueueRecord::new_media(
            url,
            destination,
            draft.not_before_ms,
            draft.variant_id,
            draft.quality_label,
            tools,
        );
        record.apply(origin);
        let id = record.id.clone();
        let mut state = self.inner.lock().expect("desktop jobs poisoned");
        self.reconcile_locked(&mut state);
        state.records.push(record);
        self.reconcile_locked(&mut state);
        self.save_locked(&mut state)?;
        Ok(find_record(&state, &id)?.view.clone())
    }
}
