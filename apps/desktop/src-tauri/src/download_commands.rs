use crate::{Engine, job_id, off_thread, send_job, text, unexpected, view};
use fetchpath_browser_inbox::{
    CompatibilityAuthentication, MAX_COMPATIBILITY_CREDENTIAL_BYTES, seal_compatibility_credential,
};
use fetchpath_protocol::command::{Command, JobInput, JobRequest, MirrorInput, PolicyPatch};
use fetchpath_protocol::message::CommandResult;
use fetchpath_protocol::model::{JobPriority, SealedCompatibilityCredential};
use fetchpath_protocol::{ProtocolError, Timestamp};
use serde::Deserialize;
use std::fs::File;
use std::io::Read;
use std::path::{Component, Path, PathBuf, Prefix};
use std::sync::Arc;

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(crate) enum FileSource {
    Mirrors {
        urls: Vec<String>,
    },
    Metalink {
        path: String,
    },
    Compatibility {
        url: String,
        authentication: Option<Authentication>,
        tls_ca: Option<PathBuf>,
        known_hosts: Option<PathBuf>,
    },
}

// Tauri owns transient copies of the incoming request. This copy is scoped
// to the sealing step and is wiped when dropped, including on validation errors.
#[derive(Deserialize)]
#[serde(transparent)]
pub(crate) struct Secret(String);

impl Drop for Secret {
    fn drop(&mut self) {
        let mut bytes = std::mem::take(&mut self.0).into_bytes();
        bytes.fill(0);
        std::hint::black_box(&mut bytes);
    }
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(crate) enum Authentication {
    Password {
        username: Secret,
        password: Secret,
    },
    SshKey {
        username: Secret,
        private_key: PathBuf,
        passphrase: Option<Secret>,
    },
}

impl Authentication {
    fn for_sealing(&self) -> CompatibilityAuthentication<'_> {
        match self {
            Self::Password { username, password } => CompatibilityAuthentication::Password {
                username: &username.0,
                password: &password.0,
            },
            Self::SshKey {
                username,
                private_key,
                passphrase,
            } => CompatibilityAuthentication::SshKey {
                username: &username.0,
                private_key,
                passphrase: passphrase.as_ref().map(|secret| secret.0.as_str()),
            },
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct FileOptions {
    destination: String,
    checksum: Option<String>,
    not_before_ms: Option<u64>,
}

impl FileOptions {
    fn create(self, input: JobInput) -> Command {
        Command::CreateJob {
            request: JobRequest::File {
                input,
                destination: view::destination(&self.destination),
                expected_sha256: self.checksum.filter(|sum| !sum.trim().is_empty()),
                not_before: view::at(self.not_before_ms),
            },
        }
    }
}

fn mirror_input(urls: Vec<String>) -> Result<JobInput, String> {
    if urls.len() < 2 {
        return Err("Enter at least two mirror addresses for the same file.".into());
    }
    let mirrors = urls
        .iter()
        .map(|url| {
            let url = url.trim();
            let (scheme, _) = source_address(url, "Enter HTTP or HTTPS mirror addresses.")?;
            if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
                return Err("Enter HTTP or HTTPS mirror addresses.".into());
            }
            Ok(MirrorInput {
                url: view::link(url)?,
                priority: None,
                location: None,
            })
        })
        .collect::<Result<Vec<_>, String>>()?;
    Ok(JobInput::Mirrors {
        mirrors,
        expected_bytes: None,
        piece_length: None,
        piece_sha256s: Vec::new(),
    })
}

fn metalink_input(path: String) -> Result<JobInput, String> {
    let file = Path::new(&path);
    if !file.is_absolute()
        || !file
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("meta4"))
    {
        return Err("Choose a local .meta4 file.".into());
    }
    Ok(JobInput::MetalinkFile {
        path,
        file_index: None,
    })
}

// Disallow the spellings a URL parser could normalize before checking
// the authority, such as backslashes or embedded tabs.
fn source_address<'a>(url: &'a str, invalid: &str) -> Result<(&'a str, &'a str), String> {
    let (scheme, rest) = url.split_once("://").ok_or(invalid)?;
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.contains('@') {
        return Err("Remove the user name and password from the address.".into());
    }
    if authority.is_empty() || url.contains('\\') || url.chars().any(char::is_whitespace) {
        return Err(invalid.into());
    }
    Ok((scheme, rest))
}

fn plain_credential_path(path: &Path) -> bool {
    if !path.is_absolute()
        || !matches!(
            path.components().next(),
            Some(Component::Prefix(prefix)) if matches!(prefix.kind(), Prefix::Disk(_) | Prefix::UNC(..))
        )
    {
        return false;
    }
    path.components().all(|component| match component {
        Component::ParentDir => false,
        Component::Normal(part) => part.to_str().is_some_and(|part| {
            let stem = part
                .split('.')
                .next()
                .unwrap_or(part)
                .trim_end_matches(' ')
                .to_uppercase();
            let numbered_device = stem
                .strip_prefix("COM")
                .or_else(|| stem.strip_prefix("LPT"))
                .is_some_and(|suffix| {
                    matches!(
                        suffix,
                        "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
                    )
                });
            !numbered_device
                && !matches!(
                    stem.as_str(),
                    "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
                )
                && part == part.trim_end_matches(['.', ' '])
                && !part.chars().any(|ch| {
                    ch.is_control()
                        || matches!(
                            ch,
                            '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*'
                            | '\u{2028}'..='\u{202E}' | '\u{2066}'..='\u{2069}'
                        )
                })
        }),
        _ => true,
    })
}

fn seal_credential(
    url: &str,
    authentication: Option<Authentication>,
    tls_ca: Option<&Path>,
    known_hosts: Option<&Path>,
) -> Result<SealedCompatibilityCredential, String> {
    let url = url.trim();
    let (scheme, rest) = source_address(url, "Enter a valid FTP, FTPS or SFTP address.")?;
    if !["ftp", "ftps", "sftp"]
        .iter()
        .any(|supported| scheme.eq_ignore_ascii_case(supported))
    {
        return Err("Enter an FTP, FTPS or SFTP address.".into());
    }
    if url.contains(['?', '#']) {
        return Err("FTP, FTPS and SFTP addresses cannot include a query or fragment.".into());
    }
    let sftp = scheme.eq_ignore_ascii_case("sftp");
    if sftp && (known_hosts.is_none() || authentication.is_none()) {
        return Err("SFTP requires sign-in details and a known_hosts file.".into());
    }
    if !sftp
        && (known_hosts.is_some() || matches!(authentication, Some(Authentication::SshKey { .. })))
    {
        return Err("SSH keys and known_hosts files are for SFTP addresses.".into());
    }
    if tls_ca.is_some() && !scheme.eq_ignore_ascii_case("ftps") {
        return Err("A CA bundle is for FTPS addresses.".into());
    }
    let private_key = match &authentication {
        Some(Authentication::SshKey { private_key, .. }) => Some(private_key.as_path()),
        _ => None,
    };
    for (path, label) in [
        (private_key, "the SSH private key"),
        (tls_ca, "the CA bundle"),
        (known_hosts, "the known_hosts file"),
    ] {
        if path.is_some_and(|path| !plain_credential_path(path)) {
            return Err(format!("Choose a full, plain Windows path for {label}."));
        }
    }
    // The engine expects these scheme prefixes in lower case.
    let url = view::link(&format!("{}://{rest}", scheme.to_ascii_lowercase()))?;
    let tls_ca_pem = tls_ca.map(read_ca_bundle).transpose()?;
    let sealed = seal_compatibility_credential(
        url.expose(),
        authentication.as_ref().map(Authentication::for_sealing),
        tls_ca_pem.as_deref(),
        known_hosts,
    )
    .map_err(|_| "Windows could not protect these transfer details.")?;
    Ok(SealedCompatibilityCredential::new(sealed))
}

fn read_ca_bundle(path: &Path) -> Result<Vec<u8>, String> {
    const LIMIT: usize = MAX_COMPATIBILITY_CREDENTIAL_BYTES / 4;
    let mut bytes = Vec::new();
    File::open(path)
        .and_then(|file| file.take((LIMIT + 1) as u64).read_to_end(&mut bytes))
        .map_err(|_| "The CA bundle could not be read.")?;
    if bytes.is_empty() || bytes.len() > LIMIT {
        return Err("Choose a non-empty PEM CA bundle of at most 128 KiB.".into());
    }
    Ok(bytes)
}

fn create_credential_download(
    mut send: impl FnMut(Command) -> Result<CommandResult, ProtocolError>,
    options: FileOptions,
    sealed: SealedCompatibilityCredential,
) -> Result<view::JobView, String> {
    let credential_ref =
        match send(Command::RegisterCompatibilityCredential { sealed }).map_err(text)? {
            CommandResult::CompatibilityCredentialRegistered { credential_ref } => credential_ref,
            other => return Err(unexpected(&other)),
        };
    let created = send(options.create(JobInput::CredentialRef {
        credential_ref: credential_ref.clone(),
    }));
    match created {
        Ok(CommandResult::Job { job }) => Ok(view::job(&job, Timestamp::now())),
        other => {
            // The engine refuses to forget a reference already bound to a job.
            let _ = send(Command::ForgetCompatibilityCredential { credential_ref });
            Err(match other {
                Ok(result) => unexpected(&result),
                Err(error) => text(error),
            })
        }
    }
}

#[tauri::command]
pub(crate) async fn start_file_download(
    source: FileSource,
    options: FileOptions,
    engine: Engine<'_>,
) -> Result<view::JobView, String> {
    let engine = Arc::clone(&engine);
    off_thread(move || match source {
        FileSource::Mirrors { urls } => send_job(&engine, options.create(mirror_input(urls)?)),
        FileSource::Metalink { path } => send_job(&engine, options.create(metalink_input(path)?)),
        FileSource::Compatibility {
            url,
            authentication,
            tls_ca,
            known_hosts,
        } => {
            let sealed = seal_credential(
                &url,
                authentication,
                tls_ca.as_deref(),
                known_hosts.as_deref(),
            )?;
            create_credential_download(|command| engine.send(command), options, sealed)
        }
    })
    .await
}

#[tauri::command]
pub(crate) async fn update_download_policy(
    id: String,
    priority: Option<JobPriority>,
    max_bytes_per_second: Option<u64>,
    engine: Engine<'_>,
) -> Result<view::JobView, String> {
    let engine = Arc::clone(&engine);
    off_thread(move || {
        send_job(
            &engine,
            Command::UpdatePolicy {
                job_id: job_id(&id)?,
                patch: PolicyPatch {
                    schedule: None,
                    priority,
                    max_bytes_per_second,
                },
            },
        )
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use fetchpath_protocol::command::CommandEnvelope;
    use fetchpath_protocol::{ClientId, CredentialRef};
    use serde_json::{Value, json};

    fn options() -> FileOptions {
        FileOptions {
            destination: r"C:\Downloads\file.zip".into(),
            checksum: None,
            not_before_ms: None,
        }
    }

    fn fixture(command: Command) -> Value {
        let envelope = CommandEnvelope::new(ClientId::random(), command);
        let encoded = serde_json::to_string(&envelope).unwrap();
        assert_eq!(
            serde_json::from_str::<CommandEnvelope>(&encoded).unwrap(),
            envelope
        );
        let json: Value = serde_json::from_str(&encoded).unwrap();
        assert_eq!(json["schema_version"], 1);
        json["payload"].clone()
    }

    #[test]
    fn each_multi_source_submission_is_one_file_request() {
        let mirror = options().create(
            mirror_input(vec![
                "https://example.test/file.zip".into(),
                "https://mirror.example.test/file.zip".into(),
            ])
            .unwrap(),
        );
        assert_eq!(
            fixture(mirror),
            json!({
                "type": "CreateJob",
                "request": {
                    "kind": "file",
                    "destination": { "path": r"C:\Downloads\file.zip", "conflict": "ask" },
                    "input": {
                        "type": "mirrors",
                        "mirrors": [
                            { "url": "https://example.test/file.zip" },
                            { "url": "https://mirror.example.test/file.zip" }
                        ]
                    }
                }
            })
        );
        let path = r"C:\Downloads\file.meta4";
        let metalink = options().create(metalink_input(path.into()).unwrap());
        assert_eq!(
            fixture(metalink)["request"]["input"],
            json!({ "type": "metalink_file", "path": path })
        );
    }

    #[test]
    fn compatibility_rejects_user_info_before_sealing() {
        for address in [
            "ftp://sample-user:sample-secret@example.test/file.zip",
            "ftps://sample-user@example.test/file.zip",
            "sftp://@example.test/file.zip",
        ] {
            let error = seal_credential(address, None, None, None).unwrap_err();
            assert!(error.contains("Remove the user name and password"));
            assert!(!error.contains("sample-secret"));
        }
        assert!(
            seal_credential("sftp://example.test/file.zip", None, None, None)
                .unwrap_err()
                .contains("known_hosts")
        );
    }

    #[test]
    fn mirrors_reject_user_info_and_non_http_schemes() {
        for address in [
            "https://sample-user:sample-secret@example.test/file.zip",
            "https://%75ser:%73ecret@example.test/file.zip",
            "https://@example.test/file.zip",
            "https:///sample-user@example.test/file.zip",
            "ftp://example.test/file.zip",
        ] {
            let error = mirror_input(vec!["https://example.test/file.zip".into(), address.into()])
                .unwrap_err();
            assert!(!error.contains(address));
            assert!(!error.contains("sample-secret"));
        }
        assert!(
            mirror_input(vec![
                "http://example.test/file@mirror.zip".into(),
                "https://mirror.example.test/file.zip?tag=@home".into(),
            ])
            .is_ok()
        );
    }

    #[test]
    fn compatibility_requires_plain_absolute_paths_before_sealing() {
        let key = |path: &str| Authentication::SshKey {
            username: Secret("fixture-user".into()),
            private_key: path.into(),
            passphrase: None,
        };
        let sftp = "sftp://example.test/file.zip";
        let hosts = Path::new(r"\\server\share\known_hosts");
        for path in [
            r"relative\credential.pem",
            r"C:credential.pem",
            r"C:\keys\..\credential.pem",
            r"\\.\C:\credential.pem",
            r"\\?\C:\credential.pem",
            r"C:\NUL.pem",
            r"C:\credential.pem:stream",
        ] {
            assert!(
                seal_credential(sftp, Some(key(path)), None, Some(hosts))
                    .unwrap_err()
                    .contains("for the SSH private key")
            );
            assert!(
                seal_credential(
                    sftp,
                    Some(key(r"C:\credential.pem")),
                    None,
                    Some(Path::new(path))
                )
                .unwrap_err()
                .contains("for the known_hosts file")
            );
            assert!(
                seal_credential(
                    "ftps://example.test/file.zip",
                    None,
                    Some(Path::new(path)),
                    None
                )
                .unwrap_err()
                .contains("for the CA bundle")
            );
        }
        assert!(seal_credential(sftp, Some(key(r"C:\credential.pem")), None, Some(hosts)).is_ok());
    }

    fn password_source() -> (String, Authentication) {
        (
            "ftps://example.test/file.zip".into(),
            Authentication::Password {
                username: Secret("fixture-user".into()),
                password: Secret("fixture-only-password".into()),
            },
        )
    }

    #[test]
    fn compatibility_registers_only_ciphertext_and_creates_by_reference() {
        let (url, authentication) = password_source();
        let sealed = seal_credential(&url, Some(authentication), None, None).unwrap();
        let credential_ref = CredentialRef::random();
        let mut commands = Vec::new();
        let view = create_credential_download(
            |command| {
                let debug = format!("{command:?}");
                let wire = fixture(command);
                for secret in ["fixture-user", "fixture-only-password", url.as_str()] {
                    assert!(!wire.to_string().contains(secret));
                    assert!(!debug.contains(secret));
                }
                let result = match wire["type"].as_str().unwrap() {
                    "RegisterCompatibilityCredential" => {
                        let ciphertext = wire["sealed"].as_str().unwrap();
                        assert!(!ciphertext.is_empty());
                        assert!(!debug.contains(ciphertext));
                        CommandResult::CompatibilityCredentialRegistered {
                            credential_ref: credential_ref.clone(),
                        }
                    }
                    "CreateJob" => {
                        assert_eq!(
                            wire["request"]["input"],
                            json!({ "type": "credential_ref", "credential_ref": credential_ref })
                        );
                        let job = serde_json::from_value(json!({
                        "job_id": "3f1c2a9b-0000-4000-8000-000000000001",
                        "kind": "file", "state": "queued", "job_revision": 1, "last_seq": 1,
                        "source_display": "ftps://example.test/file.zip",
                        "destination": r"C:\Downloads\file.zip",
                        "progress": { "bytes_received": 0 }, "created_at": "2026-11-27T10:00:00Z"
                    })).unwrap();
                        CommandResult::Job { job }
                    }
                    other => panic!("unexpected command: {other}"),
                };
                commands.push(wire["type"].as_str().unwrap().to_owned());
                Ok(result)
            },
            options(),
            sealed,
        )
        .unwrap();
        assert_eq!(commands, ["RegisterCompatibilityCredential", "CreateJob"]);
        for secret in [
            "fixture-user",
            "fixture-only-password",
            credential_ref.as_str(),
        ] {
            assert!(!serde_json::to_string(&view).unwrap().contains(secret));
            assert!(!format!("{view:?}").contains(secret));
        }
    }

    #[test]
    fn failed_create_forgets_the_unbound_reference() {
        let credential_ref = CredentialRef::random();
        let rejection = ProtocolError::malformed("enqueue failed");
        let mut forgotten = false;
        let result = create_credential_download(
            |command| match command {
                Command::RegisterCompatibilityCredential { .. } => {
                    Ok(CommandResult::CompatibilityCredentialRegistered {
                        credential_ref: credential_ref.clone(),
                    })
                }
                Command::CreateJob { .. } => Err(rejection.clone()),
                Command::ForgetCompatibilityCredential {
                    credential_ref: sent,
                } => {
                    assert_eq!(sent, credential_ref);
                    forgotten = true;
                    Ok(CommandResult::CompatibilityCredentialForgotten)
                }
                other => panic!("unexpected command: {other:?}"),
            },
            options(),
            SealedCompatibilityCredential::new("Zml4dHVyZQ==".into()),
        );
        assert_eq!(result.unwrap_err(), rejection.message);
        assert!(forgotten);
    }
}
