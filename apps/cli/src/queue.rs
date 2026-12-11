//! The queue commands, each a thin call to the engine (FP-058).
//!
//! `--json` prints protocol types exactly as the engine sends them: one
//! `CommandResult` per line (one per job for commands that take several),
//! events and progress as `ServerMessage`s, and a failure as `{"error": …}`.

use crate::client::{self, EXIT_ENGINE, Engine};
use crate::compatibility;
use crate::download::{self, EXIT_CANCELLED, EXIT_USAGE};
use crate::wait::{self, OnInterrupt};
use crate::when;
use fetchpath_protocol::command::{
    Command, ConflictPolicy, DestinationIntent, JobFilter, JobInput, JobRequest, MirrorInput,
    PolicyPatch, Schedule,
};
use fetchpath_protocol::message::{CommandResult, ControlOutcome, EventPayload, ServerMessage};
use fetchpath_protocol::model::{
    EngineSettings, HubTransfer, JobDetails, JobPriority, LinkKind, MediaInspection,
    MediaVariantKind,
};
use fetchpath_protocol::{JobId, JobSnapshot, ProtocolError, SensitiveUrl, StreamItem, Timestamp};
use std::collections::HashMap;
use std::io::{BufRead, IsTerminal, Read};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Flags and positional words, parsed the same way for every command.
pub(crate) struct Args {
    pub words: Vec<String>,
    json: bool,
    quiet: bool,
    pub all: bool,
    pub active: bool,
    pub failed: bool,
    pub finished: bool,
    pub paused: bool,
    pub approvals: bool,
    wait: bool,
    pub to: Option<String>,
    pub sha256: Option<String>,
    pub quality: Option<String>,
    pub at: Option<String>,
    pub limit: Option<u32>,
    /// `None` leaves the choice to the engine: on for a person.
    pub discover_peers: Option<bool>,
    pub upload: bool,
    mirrors: Vec<String>,
    file_index: Option<usize>,
    policy: PolicyPatch,
    compatibility: compatibility::Options,
}

/// Which flags a command accepts; anything else is refused.
const VALUE_FLAGS: &[&str] = &[
    "--to",
    "--sha256",
    "--quality",
    "--at",
    "--limit",
    "--mirror",
    "--file-index",
    "--priority",
    "--limit-rate",
    "--username",
    "--private-key",
    "--ca-bundle",
    "--known-hosts",
];

pub(crate) fn parse(args: &[String], allowed: &[&str]) -> Result<Args, String> {
    let mut parsed = Args {
        words: Vec::new(),
        json: false,
        quiet: false,
        all: false,
        active: false,
        failed: false,
        finished: false,
        paused: false,
        approvals: false,
        wait: false,
        to: None,
        sha256: None,
        quality: None,
        at: None,
        limit: None,
        discover_peers: None,
        upload: false,
        mirrors: Vec::new(),
        file_index: None,
        policy: PolicyPatch::default(),
        compatibility: compatibility::Options::default(),
    };
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        let (flag, inline) = match arg.split_once('=') {
            Some((flag, value)) if flag.starts_with("--") => (flag, Some(value.to_owned())),
            _ => (arg.as_str(), None),
        };
        let flag = match flag {
            "-q" => "--quiet",
            "--completed" => "--finished",
            other => other,
        };
        if !flag.starts_with('-') || flag == "-" {
            parsed.words.push(arg.clone());
            continue;
        }
        if !allowed.contains(&flag) {
            return Err(format!(
                "unknown option {}",
                compatibility::option_label(flag)
            ));
        }
        if VALUE_FLAGS.contains(&flag) {
            let value = match inline {
                Some(value) => value,
                None => iter
                    .next()
                    .filter(|value| !value.starts_with("--"))
                    .ok_or_else(|| format!("{flag} needs a value after it"))?
                    .clone(),
            };
            match flag {
                "--to" => parsed.to = Some(value),
                "--sha256" => parsed.sha256 = Some(value),
                "--quality" => parsed.quality = Some(value),
                "--at" => parsed.at = Some(value),
                "--mirror" => parsed.mirrors.push(value),
                "--file-index" => {
                    parsed.file_index = Some(
                        value
                            .parse()
                            .map_err(|_| "--file-index needs a zero-based whole number")?,
                    )
                }
                "--priority" => {
                    parsed.policy.priority = Some(match value.to_ascii_lowercase().as_str() {
                        "high" => JobPriority::High,
                        "normal" => JobPriority::Normal,
                        "low" => JobPriority::Low,
                        _ => return Err("--priority needs high, normal, or low".into()),
                    })
                }
                "--limit-rate" => parsed.policy.max_bytes_per_second = Some(rate(&value)?),
                "--username" => parsed.compatibility.username = Some(value),
                "--private-key" => parsed.compatibility.private_key = Some(value.into()),
                "--ca-bundle" => parsed.compatibility.ca_bundle = Some(value.into()),
                "--known-hosts" => parsed.compatibility.known_hosts = Some(value.into()),
                "--limit" => {
                    parsed.limit = Some(
                        value
                            .parse()
                            .map_err(|_| "--limit needs a whole number".to_owned())?,
                    )
                }
                _ => unreachable!("every value flag is handled"),
            }
            continue;
        }
        match flag {
            "--json" => parsed.json = true,
            "--quiet" => parsed.quiet = true,
            "--all" => parsed.all = true,
            "--active" => parsed.active = true,
            "--failed" => parsed.failed = true,
            "--finished" => parsed.finished = true,
            "--paused" => parsed.paused = true,
            "--approvals" => parsed.approvals = true,
            "--wait" => parsed.wait = true,
            "--discover-peers" => parsed.discover_peers = Some(true),
            "--upload" => parsed.upload = true,
            "--password-stdin" => parsed.compatibility.password_stdin = true,
            "--passphrase-prompt" => parsed.compatibility.passphrase_prompt = true,
            "--now" if inline.is_none() => parsed.policy.schedule = Some(Schedule::Now),
            "--now" => return Err("--now takes no value".into()),
            _ => unreachable!("every allowed flag is handled"),
        }
    }
    Ok(parsed)
}

fn usage(message: &str) -> i32 {
    eprintln!("fetchpath: {message}\nRun `fetchpath --help` for usage.");
    EXIT_USAGE
}

/// Parses, connects and runs `body`, turning an error into its exit code.
fn with_engine(
    args: &[String],
    allowed: &[&str],
    body: impl FnOnce(&mut Engine, &Args) -> Result<i32, ProtocolError>,
) -> i32 {
    let parsed = match parse(args, allowed) {
        Ok(parsed) => parsed,
        Err(message) => return usage(&message),
    };
    match Engine::connect().and_then(|mut engine| body(&mut engine, &parsed)) {
        Ok(code) => code,
        Err(error) => client::fail(&error, parsed.json),
    }
}

// ---------------------------------------------------------------- add

pub fn add(args: &[String]) -> i32 {
    if let Err(message) = compatibility::reject_secret_args(args) {
        return usage(message);
    }
    let mut allowed = vec![
        "--to",
        "--sha256",
        "--quality",
        "--at",
        "--wait",
        "--json",
        "--quiet",
        "--discover-peers",
        "--upload",
        "--mirror",
        "--file-index",
        "--priority",
        "--limit-rate",
    ];
    allowed.extend_from_slice(compatibility::FLAGS);
    let mut parsed = match parse(args, &allowed) {
        Ok(parsed) => parsed,
        Err(message) => return usage(&message),
    };
    if let Err(message) = prepare_add(&mut parsed) {
        return usage(message);
    }
    let links = parsed
        .words
        .iter()
        .map(|link| (link.clone(), None))
        .collect::<Vec<_>>();
    add_links(&parsed, &links, true)
}

fn prepare_add(parsed: &mut Args) -> Result<(), &'static str> {
    let has_mirrors = !parsed.mirrors.is_empty();
    if has_mirrors {
        if parsed.words.len() > 1 {
            return Err("--mirror accepts at most one primary HTTP or HTTPS link.");
        }
        if let Some(primary) = parsed.words.pop() {
            parsed.mirrors.insert(0, primary);
        }
        if !parsed.mirrors.iter().all(|url| {
            url::Url::parse(url)
                .is_ok_and(|url| matches!(url.scheme(), "http" | "https") && url.has_host())
        }) {
            return Err("Every mirror needs an HTTP or HTTPS link.");
        }
        parsed.words.push(parsed.mirrors[0].clone());
    }
    if parsed.words.is_empty() {
        return Err("add needs a link, a Metalink file, or --mirror URL.");
    }
    let has_metalink = parsed.words.iter().any(|link| is_local_metalink(link));
    let protocol = parsed
        .words
        .iter()
        .find_map(|link| compatibility::scheme(link));
    if let Some(protocol) = protocol {
        if parsed.words.len() != 1 {
            return Err("Add FTP, FTPS, and SFTP downloads one at a time.");
        }
        parsed.compatibility.validate(&parsed.words[0], protocol)?;
    } else if parsed.compatibility.supplied() {
        return Err("Credential options require an FTP, FTPS, or SFTP link.");
    }
    if parsed.file_index.is_some() && (!has_metalink || parsed.words.len() != 1) {
        return Err("--file-index requires a single local Metalink file.");
    }
    if (has_mirrors || has_metalink || protocol.is_some())
        && (parsed.quality.is_some() || parsed.upload || parsed.discover_peers.is_some())
    {
        return Err(
            "Mirrors, Metalink files, and FTP, FTPS, or SFTP links cannot use --quality, --upload, or --discover-peers.",
        );
    }
    Ok(())
}

pub(crate) fn is_local_metalink(source: &str) -> bool {
    !source.contains("://")
        && Path::new(source)
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| {
                ext.eq_ignore_ascii_case("meta4") || ext.eq_ignore_ascii_case("metalink")
            })
}

/// Adds a torrent. Peer discovery is on for a person (`--discover-peers` is
/// accepted and changes nothing); upload remains off unless the person asks for it in this command.
pub fn torrent(args: &[String]) -> i32 {
    if let Err(message) = compatibility::reject_secret_args(args) {
        return usage(message);
    }
    let allowed = ["--to", "--discover-peers", "--upload", "--wait", "--json"];
    let parsed = match parse(args, &allowed) {
        Ok(parsed) => parsed,
        Err(message) => return usage(&message),
    };
    let [source] = parsed.words.as_slice() else {
        return usage("torrent needs one magnet, HTTPS .torrent link, or local .torrent file");
    };
    // Without --to the engine picks the folder: the default folder and rules
    // decide where, and the torrent's own name decides what.
    let destination = parsed.to.as_deref().unwrap_or("");
    let outcome = Engine::connect().and_then(|mut engine| {
        let job = create_torrent_job(&engine, source, destination, Some(true), parsed.upload)?;
        if parsed.json {
            client::print_json(&CommandResult::Job { job: job.clone() });
        } else {
            eprintln!("{}", torrent_note());
            println!(
                "Added torrent {}  {}",
                client::short_id(&job),
                job.destination.as_deref().unwrap_or(destination)
            );
        }
        if parsed.wait {
            client::catch_interrupt();
            let waited = wait::follow(&mut engine, job, !parsed.json, OnInterrupt::Leave)?;
            Ok(client::job_exit_code(&waited.job))
        } else {
            Ok(0)
        }
    });
    match outcome {
        Ok(code) => code,
        Err(error) => client::fail(&error, parsed.json),
    }
}

/// What a person should know after adding a torrent.
pub(crate) fn torrent_note() -> &'static str {
    "Peers can see your IP address. Upload stays off unless you add --upload. Cancel stops all peer activity."
}

pub(crate) fn create_torrent_job(
    engine: &Engine,
    source: &str,
    destination: &str,
    discover_peers: Option<bool>,
    upload: bool,
) -> Result<JobSnapshot, ProtocolError> {
    create_torrent_with_policy(engine, source, destination, discover_peers, upload, None)
}

fn create_torrent_with_policy(
    engine: &Engine,
    source: &str,
    destination: &str,
    discover_peers: Option<bool>,
    upload: bool,
    policy: Option<&PolicyPatch>,
) -> Result<JobSnapshot, ProtocolError> {
    let input = if is_local_torrent_file(source) {
        let path = std::fs::canonicalize(source)
            .map_err(|_| client::input_error("That .torrent file could not be found."))?;
        JobInput::TorrentFile {
            path: path.display().to_string(),
        }
    } else {
        let url = SensitiveUrl::try_from(source.to_owned())
            .map_err(|_| client::input_error("That torrent link cannot be read."))?;
        JobInput::Url { url }
    };
    create_request(
        engine,
        JobRequest::Torrent {
            input,
            destination: DestinationIntent {
                path: destination.to_owned(),
                conflict: ConflictPolicy::Ask,
            },
            not_before: None,
            discover_peers,
            upload,
        },
        policy,
    )
}

/// `fetchpath batch FILE|-`: one link per line, optionally followed by a
/// destination; blank lines and lines starting with `#` are skipped.
pub fn batch(args: &[String]) -> i32 {
    if let Err(message) = compatibility::reject_secret_args(args) {
        return usage(message);
    }
    let allowed = ["--to", "--at", "--wait", "--json", "--quiet"];
    let parsed = match parse(args, &allowed) {
        Ok(parsed) => parsed,
        Err(message) => return usage(&message),
    };
    let [source] = parsed.words.as_slice() else {
        return usage("batch needs one file of links, or - to read them from standard input");
    };
    let text = if source == "-" {
        let mut lines = Vec::new();
        for line in std::io::stdin().lock().lines() {
            match line {
                Ok(line) => lines.push(line),
                Err(error) => return usage(&format!("could not read standard input: {error}")),
            }
        }
        lines.join("\n")
    } else {
        match std::fs::read_to_string(source) {
            Ok(text) => text,
            Err(error) => return usage(&format!("could not read {source}: {error}")),
        }
    };
    let links: Vec<(String, Option<String>)> = text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(|line| match line.split_once(char::is_whitespace) {
            Some((link, destination)) => (link.to_owned(), Some(destination.trim().to_owned())),
            None => (line.to_owned(), None),
        })
        .collect();
    if links.is_empty() {
        return usage("the batch has no links");
    }
    for (link, _) in &links {
        if let Err(message) = compatibility::reject_userinfo(link) {
            return usage(message);
        }
        if compatibility::scheme(link).is_some() {
            return usage("Use add for FTP, FTPS, and SFTP links.");
        }
    }
    // A batch does not look at each link first: rules by site and type
    // still apply, a rule by size cannot.
    add_links(&parsed, &links, false)
}

/// `look`: ask the engine what each link is first, so a video page is saved
/// as video and a rule by size can decide.
fn add_links(parsed: &Args, links: &[(String, Option<String>)], look: bool) -> i32 {
    if parsed.mirrors.is_empty() && links.iter().any(|(link, _)| is_torrent_link(link)) {
        if links.len() != 1 {
            return usage("add torrents one at a time");
        }
        if parsed.sha256.is_some() || parsed.quality.is_some() || parsed.at.is_some() {
            return usage("torrent links cannot use --sha256, --quality, or --at");
        }
    }
    if parsed.sha256.is_some() && links.len() > 1 {
        return usage("a checksum describes one file; add links with --sha256 one at a time");
    }
    let not_before = match parsed
        .at
        .as_deref()
        .map(|at| when::parse(at, Timestamp::now()))
    {
        None => None,
        Some(Ok(at)) => Some(at),
        Some(Err(message)) => return usage(&message),
    };
    if parsed.wait
        || has_policy_update(&parsed.policy)
        || links
            .iter()
            .any(|(link, _)| compatibility::scheme(link).is_some())
    {
        client::catch_interrupt();
    }
    let mut engine = match Engine::connect() {
        Ok(engine) => engine,
        Err(error) => return client::fail(&error, parsed.json),
    };
    if let Err(error) = engine.check_queue_mutable() {
        return client::fail(&error, parsed.json);
    }
    let mut worst = 0;
    let mut created = Vec::new();
    for (link, own_destination) in links {
        if client::interrupted() {
            return EXIT_CANCELLED;
        }
        let target = own_destination.as_deref().or(parsed.to.as_deref());
        if parsed.mirrors.is_empty() && is_repository_link(link) {
            match add_repository(&engine, parsed, link, target, not_before) {
                Ok(jobs) => created.extend(jobs),
                Err(error) => {
                    let code = report_add_error(link, &error, parsed.json);
                    if code == EXIT_CANCELLED {
                        return code;
                    }
                    worst = first_failure(worst, code);
                }
            }
            continue;
        }
        let special = !parsed.mirrors.is_empty()
            || is_local_metalink(link)
            || compatibility::scheme(link).is_some();
        let added = if special {
            add_special(&engine, parsed, link, target, not_before)
        } else if is_torrent_link(link) {
            create_torrent_with_policy(
                &engine,
                link,
                target.unwrap_or(""),
                Some(true),
                parsed.upload,
                Some(&parsed.policy),
            )
        } else {
            add_one(&engine, parsed, link, target, look, not_before)
        };
        match added {
            Ok(job) => {
                if !parsed.json && !special && is_torrent_link(link) {
                    eprintln!("{}", torrent_note());
                }
                if parsed.json {
                    client::print_json(&CommandResult::Job { job: job.clone() });
                } else if parsed.quiet {
                    println!("{}", job.job_id);
                } else {
                    let when = job
                        .not_before
                        .map(|at| format!(", starting {}", when::local(at)))
                        .unwrap_or_default();
                    println!(
                        "Added {}  {}{when}",
                        client::short_id(&job),
                        job.destination.as_deref().unwrap_or(&job.source_display)
                    );
                }
                created.push(job);
            }
            Err(error) => {
                let code = report_add_error(link, &error, parsed.json);
                if code == EXIT_CANCELLED {
                    return code;
                }
                worst = first_failure(worst, code);
            }
        }
    }
    if client::interrupted() {
        return EXIT_CANCELLED;
    }
    if !parsed.wait {
        return worst;
    }
    let live = created.len() == 1 && !parsed.json && !parsed.quiet;
    for job in created {
        match wait::follow(&mut engine, job, live, OnInterrupt::Leave) {
            Ok(waited) if waited.left => return EXIT_CANCELLED,
            Ok(waited) => {
                report_settled(&waited.job, parsed.json);
                worst = first_failure(worst, client::job_exit_code(&waited.job));
            }
            Err(error) => return client::fail(&error, parsed.json),
        }
    }
    worst
}

fn report_add_error(link: &str, error: &ProtocolError, json: bool) -> i32 {
    let code = if json {
        client::fail(error, true)
    } else {
        let link = link_label(link);
        eprintln!("fetchpath: {link}: {}", client::error_message(error));
        client::exit_code(error)
    };
    if client::interrupted() {
        EXIT_CANCELLED
    } else {
        code
    }
}

/// Names a link in an error prefix by scheme and host only, so neither
/// userinfo (even with unencoded delimiters) nor path, query or fragment is
/// echoed.
fn link_label(link: &str) -> String {
    let trimmed = link.trim();
    if !trimmed.contains("://") {
        // A local path such as a `.meta4` file carries no URL userinfo.
        return SensitiveUrl::try_from(trimmed.to_owned())
            .map_or_else(|_| "link".to_owned(), |url| url.display());
    }
    url::Url::parse(trimmed)
        .ok()
        .and_then(|url| {
            url.host_str()
                .map(|host| format!("{}://{host}", url.scheme()))
        })
        .unwrap_or_else(|| "link".to_owned())
}

fn add_special(
    engine: &Engine,
    parsed: &Args,
    link: &str,
    target: Option<&str>,
    not_before: Option<Timestamp>,
) -> Result<JobSnapshot, ProtocolError> {
    let (input, name) = if !parsed.mirrors.is_empty() {
        let mirrors = parsed
            .mirrors
            .iter()
            .map(|link| {
                Ok(MirrorInput {
                    url: SensitiveUrl::try_from(link.to_owned())
                        .map_err(|_| client::input_error("That mirror link cannot be read."))?,
                    priority: None,
                    location: None,
                })
            })
            .collect::<Result<Vec<_>, ProtocolError>>()?;
        (
            Some(JobInput::Mirrors {
                mirrors,
                expected_bytes: None,
                piece_length: None,
                piece_sha256s: Vec::new(),
            }),
            download::file_name_from_url(link),
        )
    } else if is_local_metalink(link) {
        let path = download::absolute(Path::new(link)).map_err(|e| client::input_error(&e))?;
        let name = if target.is_some_and(|value| !is_destination_folder(value)) {
            // An explicit name needs no local parse. The engine reads the manifest.
            String::new()
        } else {
            metalink_name(&path, parsed.file_index)?
        };
        (
            Some(JobInput::MetalinkFile {
                path: path.display().to_string(),
                file_index: parsed.file_index,
            }),
            name,
        )
    } else {
        (None, download::file_name_from_url(link))
    };
    let folder = if target.is_none() && parsed.mirrors.is_empty() {
        default_folder(engine)?
    } else {
        None
    };
    let path = if target.is_none() && !parsed.mirrors.is_empty() {
        PathBuf::from(name)
    } else {
        destination_path(target, folder.as_deref(), &name).map_err(|e| client::input_error(&e))?
    };
    let mut credential = None;
    let input = match input {
        Some(input) => input,
        None => {
            if client::interrupted() {
                return Err(client::interrupt_error());
            }
            let sealed = parsed.compatibility.seal(link)?;
            if client::interrupted() {
                return Err(client::interrupt_error());
            }
            let result = engine.send(Command::RegisterCompatibilityCredential { sealed })?;
            let CommandResult::CompatibilityCredentialRegistered { credential_ref } = result else {
                return Err(client::unexpected(&result));
            };
            credential = Some(credential_ref.clone());
            JobInput::CredentialRef { credential_ref }
        }
    };
    let result = create_file_job(
        engine,
        input,
        &path,
        not_before,
        parsed.sha256.clone(),
        &parsed.policy,
    );
    if result.is_err()
        && let Some(credential_ref) = credential
    {
        // The engine refuses to forget a reference already bound to a committed job.
        let _ = engine.send(Command::ForgetCompatibilityCredential { credential_ref });
    }
    result
}

fn metalink_name(path: &Path, index: Option<usize>) -> Result<String, ProtocolError> {
    let max = fetchpath_core::ParseLimits::default().max_bytes as u64;
    let unreadable =
        || client::input_error("Use a readable, regular Metalink file of at most 4 MiB.");
    let metadata = std::fs::symlink_metadata(path).map_err(|_| unreadable())?;
    if !metadata.file_type().is_file() || metadata.len() > max {
        return Err(unreadable());
    }
    let mut bytes = Vec::new();
    std::fs::File::open(path)
        .map_err(|_| unreadable())?
        .take(max + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| unreadable())?;
    let document = fetchpath_core::parse_metalink(&bytes)
        .map_err(|_| client::input_error("The Metalink file could not be parsed."))?;
    let index = index.unwrap_or(0);
    let file = document.files.get(index).ok_or_else(|| {
        client::input_error(&format!(
            "Metalink file index {index} is out of range ({} files).",
            document.files.len()
        ))
    })?;
    Path::new(&file.name)
        .file_name()
        .and_then(|name| name.to_str())
        .and_then(download::safe_file_name)
        .ok_or_else(|| client::input_error("The selected Metalink entry needs a usable file name."))
}

/// Recognize torrent input before inspecting it as an ordinary HTTP file.
pub(crate) fn is_torrent_link(source: &str) -> bool {
    if is_local_torrent_file(source) {
        return true;
    }
    if source.starts_with("magnet:?") {
        return true;
    }
    let Ok(url) = url::Url::parse(source) else {
        return false;
    };
    url.scheme() == "https" && url.path().to_ascii_lowercase().ends_with(".torrent")
}

fn is_local_torrent_file(source: &str) -> bool {
    if source.starts_with("https://")
        || source.starts_with("http://")
        || source.starts_with("magnet:")
    {
        return false;
    }
    let path = std::path::Path::new(source);
    path.extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("torrent"))
}

/// A Hugging Face link: the engine resolves it to one commit and its files.
pub(crate) fn is_repository_link(link: &str) -> bool {
    let link = link.trim();
    link.starts_with("hf://")
        || link.starts_with("https://huggingface.co/")
        || link.starts_with("https://www.huggingface.co/")
}

pub(crate) fn inspect_repository(
    engine: &Engine,
    link: &str,
) -> Result<fetchpath_protocol::model::RepositoryView, ProtocolError> {
    let url = SensitiveUrl::try_from(link.trim().to_owned())
        .map_err(|message| client::input_error(&format!("That link cannot be used: {message}.")))?;
    match engine.send(Command::InspectRepository { url })? {
        CommandResult::Repository { repository } => Ok(repository),
        other => Err(client::unexpected(&other)),
    }
}

/// Queues every file of a repository, pinned to one commit, in a folder
/// named after it, each large file checked against its stated SHA-256. One
/// job per file: each has its own checksum and subfolder, which a batch,
/// meant for links pasted together, does not allow.
pub(crate) fn queue_repository(
    engine: &Engine,
    link: &str,
    target: Option<&str>,
    not_before: Option<Timestamp>,
    policy: Option<&PolicyPatch>,
) -> Result<
    (
        fetchpath_protocol::model::RepositoryView,
        String,
        Vec<JobSnapshot>,
    ),
    ProtocolError,
> {
    let repository = inspect_repository(engine, link)?;
    let folder = match target {
        Some(folder) => PathBuf::from(folder),
        None => default_folder(engine)?
            .ok_or_else(|| client::input_error("choose a folder with --to"))?,
    };
    let folder = folder.display().to_string();
    let mut jobs = Vec::new();
    for mut request in repository.requests(&folder) {
        if let JobRequest::File { not_before: at, .. } = &mut request {
            *at = not_before;
        }
        jobs.push(create_request(engine, request, policy)?);
    }
    Ok((repository, folder, jobs))
}

/// What `add` says about a queued repository, then each path left out.
pub(crate) fn repository_lines(
    repository: &fetchpath_protocol::model::RepositoryView,
    folder: &str,
    jobs: &[JobSnapshot],
) -> Vec<String> {
    let checked = repository
        .files
        .iter()
        .filter(|file| file.sha256.is_some())
        .count();
    let mut lines = vec![format!(
        "Added {} files of {} at commit {} ({}, {} checked against their SHA-256) into {}",
        jobs.len(),
        repository.repo,
        &repository.commit[..12.min(repository.commit.len())],
        fetchpath_protocol::describe::bytes(repository.total_bytes),
        checked,
        repository.folder_in(folder)
    )];
    for path in &repository.skipped {
        lines.push(format!(
            "Left out {path}: its name cannot be saved on Windows."
        ));
    }
    lines
}

fn add_repository(
    engine: &Engine,
    parsed: &Args,
    link: &str,
    target: Option<&str>,
    not_before: Option<Timestamp>,
) -> Result<Vec<JobSnapshot>, ProtocolError> {
    if parsed.sha256.is_some() {
        return Err(client::input_error(
            "a repository states each file's checksum itself; leave out --sha256",
        ));
    }
    let (repository, folder, jobs) =
        queue_repository(engine, link, target, not_before, Some(&parsed.policy))?;
    if parsed.json {
        client::print_json(&CommandResult::Jobs { jobs: jobs.clone() });
    } else if parsed.quiet {
        for job in &jobs {
            println!("{}", job.job_id);
        }
    } else {
        for line in repository_lines(&repository, &folder, &jobs) {
            println!("{line}");
        }
    }
    Ok(jobs)
}

fn first_failure(current: i32, next: i32) -> i32 {
    if current == 0 { next } else { current }
}

fn report_settled(job: &JobSnapshot, json: bool) {
    if json {
        client::print_json(&CommandResult::Job { job: job.clone() });
        return;
    }
    let name = client::name(job);
    match (job.state, &job.error) {
        (fetchpath_protocol::model::JobState::Completed, _) => {
            println!("{}", job.destination.as_deref().unwrap_or(&name))
        }
        (_, Some(error)) => eprintln!("fetchpath: {name}: {}", client::error_message(error)),
        (state, None) => eprintln!("fetchpath: {name} is {}", client::state_name(state)),
    }
}

/// Where a job goes without `--to`: the engine's default folder when one is
/// set, otherwise Downloads.
pub(crate) fn default_folder(engine: &Engine) -> Result<Option<PathBuf>, ProtocolError> {
    let view = match engine.send(Command::GetSettings)? {
        CommandResult::Settings { view } => view,
        other => return Err(client::unexpected(&other)),
    };
    Ok(view
        .settings
        .default_destination_dir
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("USERPROFILE")
                .or_else(|| std::env::var_os("HOME"))
                .map(|home| PathBuf::from(home).join("Downloads"))
        }))
}

pub(crate) fn add_one(
    engine: &Engine,
    parsed: &Args,
    link: &str,
    target: Option<&str>,
    look: bool,
    not_before: Option<Timestamp>,
) -> Result<JobSnapshot, ProtocolError> {
    // A link that cannot be looked at is still added, as a file.
    let seen = if look {
        crate::rules::inspect(engine, link).ok()
    } else {
        None
    };
    add_named(
        engine,
        parsed,
        link,
        target,
        None,
        seen.as_ref(),
        not_before,
    )
}

/// `add_one` with a file name given instead of the one the link or page
/// suggests, and the link as already looked at (`None` treats it as a file
/// unless a quality is asked for). `name` must already be a safe file name;
/// with a folder as `target` it goes inside it, and without a target only the
/// name is sent.
pub(crate) fn add_named(
    engine: &Engine,
    parsed: &Args,
    link: &str,
    target: Option<&str>,
    name: Option<&str>,
    seen: Option<&fetchpath_protocol::model::LinkInspection>,
    not_before: Option<Timestamp>,
) -> Result<JobSnapshot, ProtocolError> {
    let url = SensitiveUrl::try_from(link.to_owned())
        .map_err(|message| client::input_error(&format!("That link cannot be used: {message}.")))?;
    // A video page is never saved as the page: the quality is the one asked
    // for, else a matching rule's, else the best up to 1080p.
    let quality = parsed.quality.clone().or_else(|| {
        let seen = seen.as_ref()?;
        (seen.kind == LinkKind::MediaPage).then(|| {
            seen.rules
                .as_ref()
                .and_then(|verdict| verdict.matched.as_ref()?.spec.then.media_quality.clone())
                .unwrap_or_else(|| "1080p".to_owned())
        })
    });
    let (request, suggested) = match &quality {
        None => (None, download::file_name_from_url(link)),
        Some(quality) => {
            let inspection = match engine.send(Command::InspectMedia { url: url.clone() })? {
                CommandResult::MediaInspection { inspection } => inspection,
                other => return Err(client::unexpected(&other)),
            };
            let variant = pick_variant(&inspection, quality)
                .map_err(|message| client::input_error(&message))?;
            let name = format!(
                "{}.{}",
                safe_title(&inspection.title, link),
                variant.extension
            );
            (Some((variant.id.clone(), variant.label.clone())), name)
        }
    };
    let suggested = name.map_or(suggested, str::to_owned);
    // Without --to only the name is sent, and the engine places it by rule
    // or in its default folder.
    let destination = match target {
        None => PathBuf::from(suggested),
        Some(_) => destination_path(target, None, &suggested)
            .map_err(|message| client::input_error(&message))?,
    };
    let request = file_or_media_request(
        url,
        &destination,
        not_before,
        parsed.sha256.clone(),
        request,
    )?;
    create_request(engine, request, Some(&parsed.policy))
}

/// Queues one job: a file, or with a chosen format (id and label) a video
/// or audio download. The engine asks before replacing an existing file.
pub(crate) fn create_job(
    engine: &Engine,
    url: SensitiveUrl,
    destination: &Path,
    not_before: Option<Timestamp>,
    sha256: Option<String>,
    media: Option<(String, String)>,
) -> Result<JobSnapshot, ProtocolError> {
    let request = file_or_media_request(url, destination, not_before, sha256, media)?;
    create_request(engine, request, None)
}

fn file_or_media_request(
    url: SensitiveUrl,
    destination: &Path,
    not_before: Option<Timestamp>,
    sha256: Option<String>,
    media: Option<(String, String)>,
) -> Result<JobRequest, ProtocolError> {
    let destination = DestinationIntent {
        path: destination.display().to_string(),
        conflict: ConflictPolicy::Ask,
    };
    let input = JobInput::Url { url };
    Ok(match media {
        None => JobRequest::File {
            input,
            destination,
            not_before,
            expected_sha256: sha256,
        },
        Some((variant_id, quality_label)) => {
            if sha256.is_some() {
                return Err(client::input_error(
                    "A checksum cannot be checked for a video or audio download.",
                ));
            }
            JobRequest::Media {
                input,
                destination,
                not_before,
                variant_id,
                quality_label,
            }
        }
    })
}

fn create_file_job(
    engine: &Engine,
    input: JobInput,
    destination: &Path,
    not_before: Option<Timestamp>,
    expected_sha256: Option<String>,
    policy: &PolicyPatch,
) -> Result<JobSnapshot, ProtocolError> {
    create_request(
        engine,
        JobRequest::File {
            input,
            destination: DestinationIntent {
                path: destination.display().to_string(),
                conflict: ConflictPolicy::Ask,
            },
            not_before,
            expected_sha256,
        },
        Some(policy),
    )
}

fn has_policy_update(patch: &PolicyPatch) -> bool {
    patch.priority.is_some() || patch.max_bytes_per_second.is_some()
}

fn create_request(
    engine: &Engine,
    mut request: JobRequest,
    policy: Option<&PolicyPatch>,
) -> Result<JobSnapshot, ProtocolError> {
    let patch = policy
        .filter(|patch| has_policy_update(patch))
        .map(|policy| {
            let start = match &mut request {
                JobRequest::File { not_before, .. }
                | JobRequest::Media { not_before, .. }
                | JobRequest::Torrent { not_before, .. } => not_before,
            };
            let schedule = start.map_or(Schedule::Now, |not_before| Schedule::At { not_before });
            // CreateJob has no policy field. Hold scheduler admission until
            // UpdatePolicy can apply the desired start time and limits together.
            *start = Some(Timestamp::from_unix_ms(253_402_300_799_000)); // 9999-12-31 UTC
            PolicyPatch {
                schedule: Some(schedule),
                ..policy.clone()
            }
        });
    // Registration precedes CreateJob. On cancellation, add_special forgets
    // the unbound reference when this check returns an error.
    if (patch.is_some()
        || matches!(
            &request,
            JobRequest::File {
                input: JobInput::CredentialRef { .. },
                ..
            }
        ))
        && client::interrupted()
    {
        return Err(client::interrupt_error());
    }
    let created = engine.send(Command::CreateJob { request })?;
    let CommandResult::Job { job } = created else {
        return Err(client::unexpected(&created));
    };
    // Once CreateJob has committed, finish its policy even after Ctrl+C.
    // The CLI reports the result, then exits 130 if it was interrupted.
    match patch {
        Some(patch) => apply_policy(engine, job.job_id.clone(), patch).map_err(|mut error| {
            error.message = format!(
                "Created job {}, but could not confirm its policy. Check its schedule and policy with `fetchpath show`. {}",
                job.job_id, error.message
            );
            error
        }),
        None => Ok(job),
    }
}

fn is_destination_folder(value: &str) -> bool {
    value.ends_with(['/', '\\']) || Path::new(value).is_dir()
}

/// A folder (it exists, or ends in a slash) gets the suggested name; any
/// other target is the file itself.
pub(crate) fn destination_path(
    target: Option<&str>,
    default_folder: Option<&Path>,
    suggested: &str,
) -> Result<PathBuf, String> {
    let folder = match target {
        None => default_folder
            .map(Path::to_path_buf)
            .ok_or("could not find your Downloads folder; give one with --to")?,
        Some(value) if is_destination_folder(value) => PathBuf::from(value),
        Some(value) => return download::absolute(Path::new(value)),
    };
    download::absolute(&folder.join(suggested))
}

fn rate(value: &str) -> Result<u64, String> {
    if value.eq_ignore_ascii_case("off") {
        return Ok(0);
    }
    let value = value.trim().strip_suffix("/s").unwrap_or(value.trim());
    let wrong = || "Use bytes per second, a rate such as 512KB/s, or off.".to_owned();
    if value.bytes().all(|byte| byte.is_ascii_digit()) {
        return value.parse().map_err(|_| wrong());
    }
    crate::rules::size(value)
        .ok()
        .filter(|rate| *rate > 0)
        .ok_or_else(wrong)
}

pub fn policy(args: &[String]) -> i32 {
    with_engine(
        args,
        &["--priority", "--limit-rate", "--at", "--now", "--json"],
        |engine, args| {
            let [reference] = args.words.as_slice() else {
                return Ok(usage("policy needs one download reference"));
            };
            let mut patch = args.policy.clone();
            if let Some(at) = &args.at {
                if patch.schedule.is_some() {
                    return Ok(usage("use either --at or --now"));
                }
                let not_before = match when::parse(at, Timestamp::now()) {
                    Ok(at) => at,
                    Err(message) => return Ok(usage(&message)),
                };
                patch.schedule = Some(Schedule::At { not_before });
            }
            if patch.priority.is_none()
                && patch.max_bytes_per_second.is_none()
                && patch.schedule.is_none()
            {
                return Ok(usage(
                    "policy needs --priority, --limit-rate, --at, or --now",
                ));
            }
            engine.check_queue_mutable()?;
            let jobs = engine.jobs(JobFilter::All)?;
            let job = client::resolve(&jobs, reference)
                .map_err(|message| client::input_error(&message))?;
            let job = apply_policy(engine, job.job_id.clone(), patch)?;
            if args.json {
                client::print_json(&CommandResult::Job { job });
            } else {
                let priority = priority_label(job.priority.unwrap_or_default());
                let rate = job
                    .max_bytes_per_second
                    .map_or_else(|| "off".to_owned(), |rate| format!("{rate} B/s"));
                println!(
                    "Updated {} (priority {priority}, per-job limit {rate})",
                    client::short_id(&job)
                );
            }
            Ok(0)
        },
    )
}

fn apply_policy(
    engine: &Engine,
    job_id: JobId,
    patch: PolicyPatch,
) -> Result<JobSnapshot, ProtocolError> {
    let result = engine.send(Command::UpdatePolicy { job_id, patch })?;
    match result {
        CommandResult::Job { job } => Ok(job),
        other => Err(client::unexpected(&other)),
    }
}

/// `best` is the tallest video, `audio` the first audio-only format;
/// anything else must equal a format's label or id, ignoring case.
pub(crate) fn pick_variant<'a>(
    inspection: &'a MediaInspection,
    quality: &str,
) -> Result<&'a fetchpath_protocol::model::MediaVariant, String> {
    let variants = &inspection.variants;
    let found = match quality.to_ascii_lowercase().as_str() {
        "best" => variants
            .iter()
            .filter(|variant| variant.kind == MediaVariantKind::Video)
            .max_by_key(|variant| (variant.height.unwrap_or(0), variant.fps.unwrap_or(0))),
        "audio" => variants
            .iter()
            .find(|variant| variant.kind == MediaVariantKind::Audio),
        wanted => variants
            .iter()
            .find(|variant| {
                variant.label.to_ascii_lowercase() == wanted
                    || variant.id.to_ascii_lowercase() == wanted
            })
            .or_else(|| {
                // A height such as 720p also accepts the tallest video
                // below it.
                let limit: u32 = wanted.strip_suffix('p')?.parse().ok()?;
                variants
                    .iter()
                    .filter(|variant| {
                        variant.kind == MediaVariantKind::Video
                            && variant.height.is_some_and(|height| height <= limit)
                    })
                    .max_by_key(|variant| (variant.height, variant.fps.unwrap_or(0)))
            }),
    };
    found.ok_or_else(|| {
        let labels: Vec<&str> = variants
            .iter()
            .map(|variant| variant.label.as_str())
            .collect();
        format!(
            "This page has no {quality:?} format. Choose best, audio, or one of: {}.",
            labels.join(", ")
        )
    })
}

/// The page title, which is untrusted text, reduced to a safe file name.
pub(crate) fn safe_title(title: &str, link: &str) -> String {
    match download::safe_file_name(title) {
        Some(name) => name,
        None => download::file_name_from_url(link),
    }
}

// ---------------------------------------------------------------- status, ls, clean, history, show

/// Formats a compact status summary of engine + queue stats for CLI and TUI.
pub(crate) fn status_lines(engine: &Engine) -> Result<Vec<(bool, String)>, ProtocolError> {
    let status = match engine.send(Command::EngineStatus)? {
        CommandResult::EngineStatus { status } => status,
        other => return Err(client::unexpected(&other)),
    };
    let stats = match engine.send(Command::QueueStats)? {
        CommandResult::QueueStats { stats } => stats,
        other => return Err(client::unexpected(&other)),
    };
    let mut lines = Vec::new();
    let speed = if stats.combined_bytes_per_second > 0 {
        format!(" at {}/s", client::bytes(stats.combined_bytes_per_second))
    } else {
        String::new()
    };
    let mut parts = Vec::new();
    if stats.running > 0 {
        parts.push(format!("{} running{speed}", stats.running));
    }
    if stats.queued > 0 {
        parts.push(format!("{} queued", stats.queued));
    }
    if stats.scheduled > 0 {
        parts.push(format!("{} scheduled", stats.scheduled));
    }
    if stats.paused > 0 {
        parts.push(format!("{} paused", stats.paused));
    }
    if stats.awaiting_approval > 0 {
        parts.push(format!("{} awaiting approval", stats.awaiting_approval));
    }
    if stats.failed > 0 {
        parts.push(format!("{} failed", stats.failed));
    }
    if stats.completed > 0 {
        parts.push(format!("{} finished", stats.completed));
    }
    let summary = if parts.is_empty() {
        "Queue is empty.".to_owned()
    } else {
        parts.join(" · ")
    };
    lines.push((false, format!("Queue    {summary}")));
    lines.push((
        false,
        format!(
            "Engine   {} running since {} ({} client{}, max {} active)",
            status.engine_version,
            when::local(status.started_at),
            status.connected_clients,
            if status.connected_clients == 1 {
                ""
            } else {
                "s"
            },
            stats.max_active_downloads,
        ),
    ));
    if stats.completed_bytes > 0 || stats.active_bytes > 0 {
        lines.push((
            false,
            format!(
                "Data     {} completed · {} in progress",
                client::bytes(stats.completed_bytes),
                client::bytes(stats.active_bytes),
            ),
        ));
    }
    if let Some(reason) = status.queue_read_only {
        lines.push((true, client::error_message(&reason).into_owned()));
    }
    if let Some(notice) = status.inbox_notice {
        lines.push((true, notice));
    }
    Ok(lines)
}

pub fn status(args: &[String]) -> i32 {
    with_engine(args, &["--json"], |engine, parsed| {
        if !parsed.words.is_empty() {
            return Ok(usage("status takes no positional arguments"));
        }
        if parsed.json {
            let status = match engine.send(Command::EngineStatus)? {
                CommandResult::EngineStatus { status } => status,
                other => return Err(client::unexpected(&other)),
            };
            let stats = match engine.send(Command::QueueStats)? {
                CommandResult::QueueStats { stats } => stats,
                other => return Err(client::unexpected(&other)),
            };
            if let Some(error) = &status.queue_read_only
                && error.code.as_str() == client::QUEUE_CORRUPT
            {
                eprintln!("{}", client::QUEUE_RECOVERY);
            }
            client::print_json(&serde_json::json!({
                "engine": status,
                "queue": stats,
            }));
            return Ok(0);
        }
        for (warn, line) in status_lines(engine)? {
            if warn {
                eprintln!("{line}");
            } else {
                println!("{line}");
            }
        }
        Ok(0)
    })
}

/// Applies `ls` / `/queue` filter flags to a single job.
pub(crate) fn matches_ls_filter(job: &JobSnapshot, parsed: &Args) -> bool {
    use fetchpath_protocol::model::JobState;
    if parsed.approvals {
        job.state == JobState::AwaitingApproval
    } else if parsed.failed {
        job.state == JobState::Failed
    } else if parsed.finished {
        job.state == JobState::Completed
    } else if parsed.paused {
        job.state == JobState::Paused
    } else if parsed.active {
        !job.state.is_terminal() && job.state != JobState::Failed
    } else {
        true
    }
}

pub fn ls(args: &[String]) -> i32 {
    with_engine(
        args,
        &[
            "--all",
            "--active",
            "--failed",
            "--finished",
            "--paused",
            "--approvals",
            "--json",
        ],
        |engine, parsed| {
            let jobs = engine.jobs(JobFilter::All)?;
            let shown: Vec<&JobSnapshot> = jobs
                .iter()
                .filter(|job| matches_ls_filter(job, parsed))
                .collect();
            if parsed.json {
                client::print_json(&CommandResult::Jobs {
                    jobs: shown.into_iter().cloned().collect(),
                });
                return Ok(0);
            }
            // Keep listing available in recovery mode and say why nothing moves.
            if let Ok(CommandResult::EngineStatus { status }) = engine.send(Command::EngineStatus)
                && let Some(reason) = status.queue_read_only
            {
                eprintln!("{}", client::error_message(&reason));
            }
            if shown.is_empty() {
                println!("No downloads.");
                return Ok(0);
            }
            print_table(&jobs, &shown);
            Ok(0)
        },
    )
}

pub(crate) struct CleanOutcome {
    pub removed: Vec<JobSnapshot>,
    pub failed: Vec<(JobSnapshot, ProtocolError)>,
}

/// Removes completed and cancelled jobs (and failed jobs when `include_failed`
/// is true) from the queue list without deleting saved files.
pub(crate) fn clean_jobs(
    engine: &Engine,
    include_failed: bool,
) -> Result<CleanOutcome, ProtocolError> {
    engine.check_queue_mutable()?;
    use fetchpath_protocol::model::JobState;
    let jobs = engine.jobs(JobFilter::All)?;
    let targets: Vec<JobSnapshot> = jobs
        .into_iter()
        .filter(|job| {
            matches!(job.state, JobState::Completed | JobState::Cancelled)
                || (include_failed && job.state == JobState::Failed)
        })
        .collect();
    let mut removed = Vec::new();
    let mut failed = Vec::new();
    for job in targets {
        match engine.send(Command::RemoveJob {
            job_id: job.job_id.clone(),
        }) {
            Ok(_) => removed.push(job),
            Err(error) => failed.push((job, error)),
        }
    }
    Ok(CleanOutcome { removed, failed })
}

pub fn clean(args: &[String]) -> i32 {
    with_engine(args, &["--failed", "--all", "--json"], |engine, parsed| {
        if !parsed.words.is_empty() {
            return Ok(usage("clean takes no positional arguments"));
        }
        let include_failed = parsed.failed || parsed.all;
        let CleanOutcome { removed, failed } = clean_jobs(engine, include_failed)?;
        if parsed.json {
            client::print_json(&serde_json::json!({
                "removed": removed.iter().map(|j| j.job_id.as_str()).collect::<Vec<_>>(),
                "count": removed.len(),
                "errors": failed.iter().map(|(j, e)| serde_json::json!({
                    "job_id": j.job_id.as_str(),
                    "error": e,
                })).collect::<Vec<_>>(),
            }));
            return Ok(if failed.is_empty() { 0 } else { 1 });
        }
        if removed.is_empty() && failed.is_empty() {
            println!("Nothing to clean.");
            return Ok(0);
        }
        if !removed.is_empty() {
            let noun = if removed.len() == 1 {
                "download"
            } else {
                "downloads"
            };
            println!(
                "Removed {} {noun} from the list (saved files kept).",
                removed.len()
            );
        }
        let mut worst = 0;
        for (job, error) in failed {
            eprintln!(
                "fetchpath: {} {}: {}",
                client::short_id(&job),
                client::name(&job),
                client::error_message(&error)
            );
            worst = first_failure(worst, client::exit_code(&error));
        }
        Ok(worst)
    })
}

pub fn history(args: &[String]) -> i32 {
    with_engine(args, &["--limit", "--json"], |engine, parsed| {
        let query = (!parsed.words.is_empty()).then(|| parsed.words.join(" "));
        let jobs = match engine.send(Command::History {
            query,
            limit: parsed.limit,
        })? {
            CommandResult::Jobs { jobs } => jobs,
            other => return Err(client::unexpected(&other)),
        };
        if parsed.json {
            client::print_json(&CommandResult::Jobs { jobs });
            return Ok(0);
        }
        if jobs.is_empty() {
            println!("No finished downloads match.");
            return Ok(0);
        }
        let all = engine.jobs(JobFilter::All)?;
        print_table(&all, &jobs.iter().collect::<Vec<_>>());
        Ok(0)
    })
}

fn print_table(all: &[JobSnapshot], shown: &[&JobSnapshot]) {
    for line in table_lines(all, shown) {
        println!("{line}");
    }
}

/// The `ls` table: a header, then one row per shown job with its index in
/// `all`.
pub(crate) fn table_lines(all: &[JobSnapshot], shown: &[&JobSnapshot]) -> Vec<String> {
    let mut lines = vec![format!(
        "{:>4}  {:<8}  {:<14}  {:<22}  NAME",
        "#", "ID", "STATE", "PROGRESS"
    )];
    for job in shown {
        let index = client::index_of(all, job).map_or(String::new(), |index| index.to_string());
        let mut amount = client::amount(&job.progress);
        if job.state == fetchpath_protocol::model::JobState::Running
            && let Some(rate) = job.progress.rate_bytes_per_second
        {
            amount = format!("{amount}  {}/s", client::bytes(rate));
        }
        lines.push(format!(
            "{index:>4}  {:<8}  {:<14}  {amount:<22}  {}",
            client::short_id(job),
            client::state_label(job),
            client::name(job)
        ));
    }
    lines
}

pub fn show(args: &[String]) -> i32 {
    with_engine(args, &["--json"], |engine, parsed| {
        if parsed.words.is_empty() {
            return Ok(usage(
                "show needs a download: its number in `fetchpath ls`, or the start of its id",
            ));
        }
        let jobs = engine.resolve(&parsed.words)?;
        for listed in jobs {
            let (job, transfer) = match job_details(engine, &listed) {
                Ok(details) => (details.job, details.hub_transfer),
                // Older protocol-v1 engines may not support detailed reads.
                Err(error) if error.code.as_str() == "contract.unsupported" => (listed, None),
                Err(error) => return Err(error),
            };
            if parsed.json {
                if let Some(transfer) = transfer {
                    let mut result = serde_json::to_value(CommandResult::Job { job })
                        .expect("protocol types serialize");
                    result["hub_transfer"] = serde_json::json!(transfer);
                    client::print_json(&result);
                } else {
                    client::print_json(&CommandResult::Job { job });
                }
                continue;
            }
            for line in job_lines(&job, transfer) {
                println!("{line}");
            }
            println!();
        }
        Ok(0)
    })
}

fn job_details(engine: &Engine, job: &JobSnapshot) -> Result<JobDetails, ProtocolError> {
    match engine.send(Command::JobDetails {
        job_id: job.job_id.clone(),
    })? {
        CommandResult::Details { details } => Ok(details),
        other => Err(client::unexpected(&other)),
    }
}

pub(crate) fn listed_job_lines(engine: &Engine, job: &JobSnapshot) -> Vec<String> {
    let transfer = job_details(engine, job)
        .ok()
        .and_then(|details| details.hub_transfer);
    job_lines(job, transfer)
}

pub(crate) fn hub_transfer_label(transfer: HubTransfer) -> &'static str {
    match transfer {
        HubTransfer::Xet => "Xet",
        HubTransfer::PinnedHttp => "Pinned HTTP",
        HubTransfer::Unknown => "Unknown",
    }
}

fn priority_label(priority: JobPriority) -> &'static str {
    match priority {
        JobPriority::High => "high",
        JobPriority::Low => "low",
        JobPriority::Normal => "normal",
        JobPriority::Unknown => "unknown",
    }
}

/// `show`'s description of one job, one field per line.
fn job_lines(job: &JobSnapshot, hub_transfer: Option<HubTransfer>) -> Vec<String> {
    let mut lines = Vec::new();
    let mut line = |key: &str, value: &str| lines.push(format!("{key:<12} {value}"));
    line("Id", job.job_id.as_str());
    line("State", client::state_label(job));
    line("Priority", priority_label(job.priority.unwrap_or_default()));
    if let Some(rate) = job.max_bytes_per_second {
        line("Rate limit", &format!("{} B/s", rate));
    }
    line("Link", &job.source_display);
    if let Some(transfer) = hub_transfer {
        line("Hub transfer", hub_transfer_label(transfer));
    }
    if let Some(destination) = &job.destination {
        line("Saved as", destination);
    }
    let amount = client::amount(&job.progress);
    if !amount.is_empty() {
        line("Progress", &amount);
    }
    if let Some(label) = &job.quality_label {
        line("Quality", label);
    }
    line("Added", &when::local(job.created_at));
    if let Some(at) = job.not_before {
        line("Starts", &when::local(at));
    }
    if let Some(at) = job.finished_at {
        line("Finished", &when::local(at));
    }
    if let Some(expected) = &job.expected_sha256 {
        line("Expected", &format!("SHA-256 {expected}"));
    }
    if let Some(fingerprint) = &job.from_paired_device {
        line(
            "Source",
            &format!("your paired computer {fingerprint}, checked against the checksum"),
        );
    }
    if job.reused_from_cache {
        line(
            "Source",
            "this computer's cache, checked again; nothing was transferred",
        );
    }
    if let Some(observed) = &job.observed_sha256 {
        line(
            "Received",
            &format!("SHA-256 {observed} (computed on this computer)"),
        );
    }
    if let Some(error) = &job.error {
        line("Problem", &format!("{} ({})", error.message, error.code));
    }
    if let Some(at) = job.retry_at {
        line(
            "Retrying",
            &format!("{} (attempt {})", when::local(at), job.attempt + 1),
        );
    }
    lines
}

// ---------------------------------------------------------------- controls

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Control {
    Pause,
    Resume,
    Cancel,
    Retry,
    Remove,
    /// Lets an agent's request that waits for the person run.
    Approve,
    /// Refuses an agent's request; it ends cancelled.
    Deny,
}

/// Selects matching jobs for `all` / `--all` bulk control actions.
/// `Cancel` is intentionally excluded so users cannot cancel everything by mistake.
pub(crate) fn bulk_targets(
    action: Control,
    jobs: &[JobSnapshot],
) -> Result<Vec<JobSnapshot>, String> {
    use fetchpath_protocol::model::JobState;
    let matched: Vec<JobSnapshot> = match action {
        Control::Pause => jobs
            .iter()
            .filter(|job| matches!(job.state, JobState::Running | JobState::Queued))
            .cloned()
            .collect(),
        Control::Resume => jobs
            .iter()
            .filter(|job| {
                job.state == JobState::Paused
                    || (job.state == JobState::Queued && job.not_before.is_some())
            })
            .cloned()
            .collect(),
        Control::Retry => jobs
            .iter()
            .filter(|job| job.state == JobState::Failed)
            .cloned()
            .collect(),
        Control::Remove => jobs
            .iter()
            .filter(|job| {
                matches!(
                    job.state,
                    JobState::Completed | JobState::Cancelled | JobState::Failed
                )
            })
            .cloned()
            .collect(),
        Control::Approve | Control::Deny => jobs
            .iter()
            .filter(|job| job.state == JobState::AwaitingApproval)
            .cloned()
            .collect(),
        Control::Cancel => {
            return Err("cancel requires explicit download ids or numbers (not `all`)".into());
        }
    };
    Ok(matched)
}

pub fn control(action: Control, args: &[String]) -> i32 {
    let allowed: &[&str] = if action == Control::Cancel {
        &["--json"]
    } else {
        &["--json", "--all"]
    };
    with_engine(args, allowed, |engine, parsed| {
        engine.check_queue_mutable()?;
        let bulk =
            parsed.all || (parsed.words.len() == 1 && parsed.words[0].eq_ignore_ascii_case("all"));
        let jobs = if bulk {
            if parsed.all && !parsed.words.is_empty() {
                return Ok(usage("use either --all or specific download ids, not both"));
            }
            let all = engine.jobs(JobFilter::All)?;
            match bulk_targets(action, &all) {
                Ok(targets) => targets,
                Err(message) => return Ok(usage(&message)),
            }
        } else {
            if parsed.words.is_empty() {
                return Ok(usage(
                    "name at least one download: its number in `fetchpath ls`, or the start of its id",
                ));
            }
            engine.resolve(&parsed.words)?
        };
        if jobs.is_empty() {
            if !parsed.json {
                println!("No matching downloads.");
            }
            return Ok(0);
        }
        let mut worst = 0;
        for job in jobs {
            match engine.send(control_command(action, &job)) {
                Ok(result) => {
                    if parsed.json {
                        client::print_json(&result);
                    } else {
                        println!("{}", describe(action, &job, &result));
                    }
                }
                Err(error) => {
                    if parsed.json {
                        client::print_json(&serde_json::json!({ "error": error }));
                    } else {
                        eprintln!(
                            "fetchpath: {} {}: {}",
                            client::short_id(&job),
                            client::name(&job),
                            client::error_message(&error)
                        );
                    }
                    worst = first_failure(worst, client::exit_code(&error));
                }
            }
        }
        Ok(worst)
    })
}

pub(crate) fn control_command(action: Control, job: &JobSnapshot) -> Command {
    let job_id = job.job_id.clone();
    match action {
        Control::Pause => Command::Pause { job_id },
        Control::Resume => Command::Resume { job_id },
        Control::Cancel => Command::Cancel {
            job_id,
            retain_partial: false,
        },
        Control::Retry => Command::Retry {
            job_id,
            expected_sha256: None,
        },
        Control::Remove => Command::RemoveJob { job_id },
        Control::Approve => Command::ApproveJob { job_id },
        Control::Deny => Command::DenyJob { job_id },
    }
}

pub(crate) fn describe(action: Control, job: &JobSnapshot, result: &CommandResult) -> String {
    let who = format!("{} {}", client::short_id(job), client::name(job));
    let outcome = match result {
        CommandResult::Control { outcome, .. } => Some(*outcome),
        _ => None,
    };
    match (action, outcome) {
        (_, Some(ControlOutcome::AlreadyTerminal)) => format!("{who} has already ended."),
        (_, Some(ControlOutcome::NoOp)) => format!("{who}: nothing to do."),
        (_, Some(ControlOutcome::TooLate)) => format!("{who} finished before it could pause."),
        (_, Some(ControlOutcome::TooLateToCancel)) => {
            format!("{who} was already being saved and was not cancelled.")
        }
        (_, Some(ControlOutcome::CancelInProgress)) => format!("{who} is already cancelling."),
        (Control::Pause, _) => format!("Pausing {who}."),
        (Control::Resume, _) => format!("Resumed {who}."),
        (Control::Cancel, _) => format!("Cancelling {who}."),
        (Control::Retry, _) => format!("Retrying {who}."),
        (Control::Remove, _) => format!("Removed {who} from the list."),
        (Control::Approve, _) => format!("Approved {who}."),
        (Control::Deny, _) => format!("Denied {who}; it will not download."),
    }
}

// ---------------------------------------------------------------- watch

pub fn watch(args: &[String]) -> i32 {
    client::catch_interrupt();
    with_engine(args, &["--json"], |engine, parsed| {
        match parsed.words.as_slice() {
            [] => watch_queue(engine, parsed.json),
            [reference] => {
                let job = engine.resolve(std::slice::from_ref(reference))?.remove(0);
                if parsed.json {
                    return watch_job_json(engine, job);
                }
                let waited = wait::follow(engine, job, true, OnInterrupt::Leave)?;
                if waited.left {
                    return Ok(EXIT_CANCELLED);
                }
                report_settled(&waited.job, false);
                Ok(client::job_exit_code(&waited.job))
            }
            _ => Ok(usage("watch follows the whole queue, or one download")),
        }
    })
}

fn watch_job_json(engine: &Engine, job: JobSnapshot) -> Result<i32, ProtocolError> {
    let subscription = engine.subscribe(Command::SubscribeJob {
        job_id: job.job_id.clone(),
        after_seq: job.last_seq,
    })?;
    client::print_json(&subscription.start);
    let mut events = subscription.events;
    let mut current = job;
    loop {
        if client::interrupted() {
            return Ok(EXIT_CANCELLED);
        }
        if client::settled(&current) {
            return Ok(client::job_exit_code(&current));
        }
        match events.next_item(Duration::from_millis(500))? {
            Some(StreamItem::Event(event)) => {
                client::print_json(&ServerMessage::Event(event));
                current = engine.job(&current.job_id)?;
            }
            Some(StreamItem::Progress(sample)) => {
                client::print_json(&ServerMessage::Progress(sample));
            }
            None => current = engine.job(&current.job_id)?,
        }
    }
}

/// Follows every job from now until Ctrl+C: one line per durable event, or
/// with `--json` every event and progress sample.
fn watch_queue(engine: &Engine, json: bool) -> Result<i32, ProtocolError> {
    let cursor = match engine.send(Command::EngineStatus)? {
        CommandResult::EngineStatus { status } => status.queue_cursor,
        other => return Err(client::unexpected(&other)),
    };
    let subscription = engine.subscribe(Command::SubscribeQueue {
        after_cursor: cursor,
    })?;
    if json {
        client::print_json(&subscription.start);
    } else if std::io::stderr().is_terminal() {
        eprintln!("Following the queue. Press Ctrl+C to stop.");
    }
    let mut names: HashMap<JobId, String> = engine
        .jobs(JobFilter::All)?
        .into_iter()
        .map(|job| (job.job_id.clone(), client::name(&job)))
        .collect();
    let mut events = subscription.events;
    while !client::interrupted() {
        match events.next_item(Duration::from_millis(500))? {
            None => {}
            Some(StreamItem::Progress(sample)) => {
                if json {
                    client::print_json(&ServerMessage::Progress(sample));
                }
            }
            Some(StreamItem::Event(event)) => {
                if json {
                    client::print_json(&ServerMessage::Event(event));
                    continue;
                }
                if let EventPayload::JobCreated { job } = &event.payload {
                    names.insert(job.job_id.clone(), client::name(job));
                }
                let name = names.get(&event.job_id).cloned().unwrap_or_default();
                if let Some(text) = event_text(&event.payload) {
                    println!(
                        "{}  {}  {text}  {name}",
                        when::local(event.occurred_at),
                        &event.job_id.as_str()[..8]
                    );
                }
            }
        }
    }
    Ok(EXIT_CANCELLED)
}

pub(crate) fn event_text(payload: &EventPayload) -> Option<String> {
    Some(match payload {
        EventPayload::JobCreated { .. } => "added".into(),
        EventPayload::StateChanged { state, .. } => client::state_name(*state).into(),
        EventPayload::PolicyChanged {
            not_before: Some(at),
        } => format!("scheduled for {}", when::local(*at)),
        EventPayload::PolicyChanged { not_before: None } => "start now".into(),
        EventPayload::SourceChanged { .. } => "new link".into(),
        EventPayload::ErrorRecorded { error } => format!("problem: {}", error.message),
        EventPayload::PublicationCompleted { .. } => "saved".into(),
        EventPayload::JobRemoved => "removed".into(),
        EventPayload::Warning { message, .. } => format!("warning: {message}"),
        _ => return None,
    })
}

// ---------------------------------------------------------------- inspect

fn format_media_inspection(inspection: &MediaInspection, hint: &str) -> Vec<String> {
    let mut lines = vec![
        inspection
            .title
            .chars()
            .filter(|c| !c.is_control())
            .collect::<String>(),
    ];
    if let Some(seconds) = inspection.duration_seconds {
        lines.push(format!("Length {}", client::duration(seconds as u64)));
    }
    for variant in &inspection.variants {
        let kind = match variant.kind {
            MediaVariantKind::Video => "video",
            MediaVariantKind::Audio => "audio",
            MediaVariantKind::Unknown => "other",
        };
        lines.push(format!(
            "  {:<24} {kind:<6} .{}",
            variant.label, variant.extension
        ));
    }
    lines.push(hint.to_owned());
    lines
}

/// Inspects a link (file, media page, or Hugging Face repository) for TUI `/inspect`.
pub(crate) fn inspect_lines(engine: &Engine, link: &str) -> Result<Vec<String>, ProtocolError> {
    let url = SensitiveUrl::try_from(link.to_owned())
        .map_err(|message| client::input_error(&format!("That link cannot be used: {message}.")))?;
    if is_repository_link(link) {
        let result = engine.send(Command::InspectRepository { url })?;
        let CommandResult::Repository { repository } = result else {
            return Err(client::unexpected(&result));
        };
        let mut lines = vec![format!(
            "Repository {} @ {} ({})",
            repository.repo,
            repository.revision,
            &repository.commit[..repository.commit.len().min(8)]
        )];
        let total: u64 = repository.files.iter().filter_map(|f| f.size).sum();
        lines.push(format!(
            "Files    {} ({})",
            repository.files.len(),
            client::bytes(total)
        ));
        for file in repository.files.iter().take(12) {
            let size = file
                .size
                .map(client::bytes)
                .unwrap_or_else(|| "?".to_owned());
            lines.push(format!("  {:<10} {}", size, file.path));
        }
        if repository.files.len() > 12 {
            lines.push(format!("  … {} more files", repository.files.len() - 12));
        }
        lines.push("Paste this link or run /add LINK to queue it.".into());
        return Ok(lines);
    }
    let inspected = match engine.send(Command::InspectLink { url: url.clone() })? {
        CommandResult::LinkInspection { inspection } => inspection,
        other => return Err(client::unexpected(&other)),
    };
    if inspected.kind == LinkKind::MediaPage {
        let result = engine.send(Command::InspectMedia { url })?;
        let CommandResult::MediaInspection { inspection } = result else {
            return Err(client::unexpected(&result));
        };
        return Ok(format_media_inspection(
            &inspection,
            "Add one with: /add LINK --quality LABEL (or best, audio)",
        ));
    }
    let mut lines = vec![format!(
        "File     {}",
        inspected.file_name.as_deref().unwrap_or("(unknown name)")
    )];
    if let Some(size) = inspected.size_bytes {
        lines.push(format!("Size     {}", client::bytes(size)));
    }
    if let Some(content_type) = &inspected.content_type {
        lines.push(format!("Type     {content_type}"));
    }
    if let Some(note) = crate::rules::card_line(inspected.rules.as_ref()) {
        lines.push(format!("Rule     {note}"));
    }
    lines.push("Paste this link or run /add LINK to download it.".into());
    Ok(lines)
}

pub fn inspect(args: &[String]) -> i32 {
    if let Err(message) = compatibility::reject_secret_args(args) {
        return usage(message);
    }
    with_engine(args, &["--json"], |engine, parsed| {
        let [link] = parsed.words.as_slice() else {
            return Ok(usage("inspect needs one link to a video or audio page"));
        };
        let url = SensitiveUrl::try_from(link.clone()).map_err(|message| {
            client::input_error(&format!("That link cannot be used: {message}."))
        })?;
        let result = engine.send(Command::InspectMedia { url })?;
        if parsed.json {
            client::print_json(&result);
            return Ok(0);
        }
        let CommandResult::MediaInspection { inspection } = result else {
            return Err(client::unexpected(&result));
        };
        for line in format_media_inspection(
            &inspection,
            "Add one with: fetchpath add LINK --quality LABEL (or best, audio)",
        ) {
            println!("{line}");
        }
        Ok(0)
    })
}

// ---------------------------------------------------------------- settings

pub fn settings(args: &[String]) -> i32 {
    with_engine(args, &["--json"], |engine, parsed| {
        if parsed.words.len() > 2 {
            return Ok(usage("settings takes at most a name and a value"));
        }
        let (json, lines) = settings_outcome(engine, &parsed.words)?;
        if parsed.json {
            client::print_json(&json);
        } else {
            for line in lines {
                println!("{line}");
            }
        }
        Ok(0)
    })
}

/// `fetchpath hub [on|off]`: the always-on engine (FP-101). Without a word
/// it says whether it is on.
pub fn hub(args: &[String]) -> i32 {
    with_engine(args, &["--json"], |engine, parsed| {
        let words: Vec<String> = match parsed.words.as_slice() {
            [] => vec!["hub-mode".into()],
            [word] if word == "on" => vec!["hub-mode".into(), "true".into()],
            [word] if word == "off" => vec!["hub-mode".into(), "false".into()],
            _ => return Ok(usage("usage: fetchpath hub [on | off] [--json]")),
        };
        let (json, _) = settings_outcome(engine, &words)?;
        if parsed.json {
            client::print_json(&json);
            return Ok(0);
        }
        for line in hub_lines(engine)? {
            println!("{line}");
        }
        Ok(0)
    })
}

/// What always on means now, for `fetchpath hub` and the terminal's `/hub`.
pub(crate) fn hub_lines(engine: &Engine) -> Result<Vec<String>, ProtocolError> {
    let on = match engine.send(Command::GetSettings)? {
        CommandResult::Settings { view } => view.settings.hub_mode.unwrap_or(false),
        other => return Err(client::unexpected(&other)),
    };
    Ok(if on {
        vec![
            "Always on: the Fetchpath engine keeps running in the background, even with no app open.".into(),
            "It starts when you sign in to Windows and keeps the computer awake while downloads run.".into(),
            "It is not a Windows service: after a restart it runs again only once you sign in.".into(),
        ]
    } else {
        vec!["Always on is off: the engine stops a minute after it has nothing left to do.".into()]
    })
}

/// Shows every setting, one, or changes one: the engine's reply for
/// `--json`, and the lines a person reads.
pub(crate) fn settings_outcome(
    engine: &Engine,
    words: &[String],
) -> Result<(serde_json::Value, Vec<String>), ProtocolError> {
    let view = match engine.send(Command::GetSettings)? {
        CommandResult::Settings { view } => view,
        other => return Err(client::unexpected(&other)),
    };
    let current = settings_map(&view.settings);
    let json =
        |result: &CommandResult| serde_json::to_value(result).expect("protocol types serialize");
    match words {
        [] => Ok((
            json(&CommandResult::Settings { view }),
            current
                .iter()
                .map(|(key, value)| format!("{} = {}", key.replace('_', "-"), plain(value)))
                .collect(),
        )),
        [key] => {
            let key = setting_key(key, &current)?;
            Ok((
                serde_json::json!({ key.clone(): current[&key] }),
                vec![plain(&current[&key])],
            ))
        }
        [key, value] => {
            let key = setting_key(key, &current)?;
            let mut next = current.clone();
            next.insert(key.clone(), setting_value(&key, &current[&key], value)?);
            let settings: EngineSettings = serde_json::from_value(serde_json::Value::Object(next))
                .map_err(|error| {
                    client::input_error(&format!("{value:?} does not suit {key}: {error}"))
                })?;
            let result = engine.send(Command::UpdateSettings { settings })?;
            let CommandResult::Settings { view } = &result else {
                return Err(client::unexpected(&result));
            };
            // The engine clamps values into range; show what it kept.
            let applied = settings_map(&view.settings);
            let line = format!("{} = {}", key.replace('_', "-"), plain(&applied[&key]));
            Ok((json(&result), vec![line]))
        }
        _ => Err(client::input_error(
            "settings takes at most a name and a value",
        )),
    }
}

/// Every setting's name as the command line spells it, for completion.
pub(crate) fn setting_names(engine: &Engine) -> Result<Vec<String>, ProtocolError> {
    match engine.send(Command::GetSettings)? {
        CommandResult::Settings { view } => Ok(settings_map(&view.settings)
            .keys()
            .map(|key| key.replace('_', "-"))
            .collect()),
        other => Err(client::unexpected(&other)),
    }
}

fn settings_map(settings: &EngineSettings) -> serde_json::Map<String, serde_json::Value> {
    let mut map = match serde_json::to_value(settings).expect("settings serialize") {
        serde_json::Value::Object(map) => map,
        _ => unreachable!("settings are an object"),
    };
    // Absent means off for this one; show it like the others.
    map.entry("start_engine_at_sign_in")
        .or_insert(serde_json::Value::Bool(false));
    for key in ["max_bytes_per_second", "max_active_per_host"] {
        map.entry(key).or_insert(serde_json::Value::from(0));
    }
    map
}

fn setting_key(
    key: &str,
    current: &serde_json::Map<String, serde_json::Value>,
) -> Result<String, ProtocolError> {
    let key = key.replace('-', "_").to_ascii_lowercase();
    if current.contains_key(&key) {
        Ok(key)
    } else {
        let names: Vec<String> = current.keys().map(|key| key.replace('_', "-")).collect();
        Err(client::input_error(&format!(
            "There is no setting {key}. Settings: {}.",
            names.join(", ")
        )))
    }
}

/// A typed value from what the person wrote, shaped like the current one.
fn setting_value(
    key: &str,
    current: &serde_json::Value,
    text: &str,
) -> Result<serde_json::Value, ProtocolError> {
    use serde_json::Value;
    let wrong = |kind: &str| client::input_error(&format!("{key} needs {kind}."));
    Ok(match current {
        _ if key == "max_bytes_per_second" => {
            Value::from(rate(text).map_err(|message| client::input_error(&message))?)
        }
        _ if key == "max_active_per_host" && text.eq_ignore_ascii_case("off") => Value::from(0),
        Value::Bool(_) => match text.to_ascii_lowercase().as_str() {
            "true" | "on" | "yes" | "1" => Value::Bool(true),
            "false" | "off" | "no" | "0" => Value::Bool(false),
            _ => return Err(wrong("on or off")),
        },
        // The disk reserve: "auto", "off" (no limit), or a size such as 10GB.
        _ if key == "disk_reserve_bytes" => {
            if text.eq_ignore_ascii_case("auto") {
                Value::Number(0.into())
            } else if text.eq_ignore_ascii_case("off") || text.eq_ignore_ascii_case("none") {
                Value::Number(1.into())
            } else {
                Value::Number(
                    crate::rules::size(text)
                        .map_err(|_| wrong("auto, off or a size such as 10GB"))?
                        .into(),
                )
            }
        }
        Value::Number(_) => Value::Number(
            text.parse::<u64>()
                .map_err(|_| wrong("a whole number"))?
                .into(),
        ),
        // "none" returns to the computer's name, which the engine reads
        // from a blank name.
        _ if key == "instance_name" => {
            if text.eq_ignore_ascii_case("none") {
                Value::String(String::new())
            } else {
                // A name, kept as the person wrote it.
                Value::String(text.to_owned())
            }
        }
        // Optional folders: "none" clears them.
        _ if key.ends_with("_dir") => {
            if text.is_empty() || text.eq_ignore_ascii_case("none") {
                Value::Null
            } else {
                Value::String(
                    download::absolute(Path::new(text))
                        .map_err(|message| client::input_error(&message))?
                        .display()
                        .to_string(),
                )
            }
        }
        _ => Value::String(text.to_ascii_lowercase()),
    })
}

fn plain(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::Null => "none".into(),
        serde_json::Value::Bool(true) => "on".into(),
        serde_json::Value::Bool(false) => "off".into(),
        serde_json::Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

/// What setup installed, read-only (FP-099): shown only for a copy that setup
/// installed. Changing it is a setup rerun, so this is a sentence, not a command.
fn print_installed_components() {
    if let Some(selection) = fetchpath_protocol::install::installed_selection() {
        println!("{}", selection.summary());
    }
}

/// `fetchpath engine status` for a person, or its protocol result.
pub fn engine_status(json: bool) -> i32 {
    let engine = Engine::attach();
    let outcome = engine
        .as_ref()
        .map_err(Clone::clone)
        .and_then(|engine| engine.send(Command::EngineStatus));
    match outcome {
        Ok(result) if json => {
            if let CommandResult::EngineStatus { status } = &result
                && status
                    .queue_read_only
                    .as_ref()
                    .is_some_and(|error| error.code.as_str() == client::QUEUE_CORRUPT)
            {
                eprintln!("{}", client::QUEUE_RECOVERY);
            }
            client::print_json(&result);
            0
        }
        Ok(CommandResult::EngineStatus { status }) => {
            println!(
                "The Fetchpath engine {} is running, started {}.",
                status.engine_version,
                when::local(status.started_at)
            );
            if let Some(instance) = &status.instance {
                println!("This Fetchpath is named {}.", instance.name);
            }
            // Its client count includes listeners that have gone but not
            // yet been noticed, so it is left to --json.
            println!(
                "{} active download{}.",
                status.active_jobs,
                if status.active_jobs == 1 { "" } else { "s" },
            );
            if let Some(reason) = &status.queue_read_only {
                eprintln!("{}", client::error_message(reason));
            }
            if let Some(notice) = &status.inbox_notice {
                println!("{notice}");
            }
            if let Ok(engine) = &engine
                && let Ok(CommandResult::Settings { view }) = engine.send(Command::GetSettings)
                && view.settings.hub_mode == Some(true)
            {
                println!(
                    "Always on: it keeps running in the background (`fetchpath hub off` to stop that)."
                );
            }
            print_installed_components();
            0
        }
        Ok(other) => client::fail(&client::unexpected(&other), false),
        Err(error) if error.code.as_str() == "contract.engine_unavailable" => {
            if json {
                client::print_json(&serde_json::json!({ "error": error }));
            } else {
                println!("The Fetchpath engine is not running.");
                print_installed_components();
            }
            EXIT_ENGINE
        }
        Err(error) => client::fail(&error, json),
    }
}

#[cfg(test)]
mod torrent_intake_tests {
    use super::*;

    #[test]
    fn recognizes_only_magnets_and_https_torrent_paths() {
        for source in [
            "magnet:?xt=urn:btih:abc",
            "https://example.test/debian.TORRENT",
            "https://example.test/debian.torrent?mirror=1",
        ] {
            assert!(is_torrent_link(source), "{source}");
        }
        for source in [
            "http://example.test/debian.torrent",
            "https://example.test/debian.torrent.zip",
            "https://example.test/file.iso?name=debian.torrent",
            "https://example.test/file.iso",
        ] {
            assert!(!is_torrent_link(source), "{source}");
        }
        assert!(is_torrent_link(r"C:\Downloads\debian.torrent"));
        assert!(is_torrent_link("debian.torrent"));
    }

    #[test]
    fn peer_discovery_is_left_to_the_engine_unless_the_flag_is_given() {
        let args =
            |flags: &[&str]| -> Vec<String> { flags.iter().map(|f| (*f).to_owned()).collect() };
        let allowed = ["--discover-peers"];
        assert_eq!(parse(&args(&[]), &allowed).unwrap().discover_peers, None);
        assert_eq!(
            parse(&args(&["--discover-peers"]), &allowed)
                .unwrap()
                .discover_peers,
            Some(true)
        );
        assert!(parse(&args(&["--no-discover-peers"]), &allowed).is_err());
    }
}

#[cfg(test)]
mod setting_tests {
    use super::*;

    #[test]
    fn the_disk_reserve_takes_auto_off_and_sizes() {
        let current = serde_json::json!(0);
        let set = |text| setting_value("disk_reserve_bytes", &current, text).unwrap();
        assert_eq!(set("auto"), serde_json::json!(0));
        assert_eq!(set("off"), serde_json::json!(1));
        assert_eq!(set("10GB"), serde_json::json!(10u64 << 30));
        assert!(setting_value("disk_reserve_bytes", &current, "lots").is_err());
    }
}
