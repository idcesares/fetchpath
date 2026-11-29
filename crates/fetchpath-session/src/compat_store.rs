//! Sealed compatibility credential store for FTP, FTPS, and SFTP jobs (FP-154).
//!
//! Credentials referenced by `JobInput::CredentialRef` are never written to
//! `queue.json`, logs, events, or `Debug` output. When the session has a
//! persistent state directory on Windows, envelopes are sealed with Windows
//! DPAPI under a domain-separated entropy string (`fetchpath-compat-v1`).
//! On in-memory sessions (or non-Windows builds where DPAPI is unavailable),
//! credentials stay strictly in process memory and are never written in
//! plaintext to disk.

use fetchpath_core::{Authentication, CompatibilityContext, CredentialSecret};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;
use uuid::Uuid;
use zeroize::{Zeroize, Zeroizing};

const COMPAT_DPAPI_ENTROPY: &[u8] = b"fetchpath-compat-v1";
use fetchpath_browser_inbox::MAX_COMPATIBILITY_CREDENTIAL_BYTES;

pub(crate) fn open_ipc(sealed: &str) -> Result<(String, CompatibilityContext), &'static str> {
    const INVALID: &str = "The sealed compatibility credential could not be opened.";
    let plaintext = Zeroizing::new(
        fetchpath_browser_inbox::unseal_compatibility_credential(sealed).map_err(|_| INVALID)?,
    );
    if plaintext.len() > MAX_COMPATIBILITY_CREDENTIAL_BYTES {
        return Err(INVALID);
    }
    let envelope: CompatEnvelope = serde_json::from_slice(&plaintext).map_err(|_| INVALID)?;
    Ok(envelope.into_parts())
}

#[derive(Clone, Serialize, Deserialize)]
enum StoredAuth {
    Password {
        username: String,
        password: String,
    },
    SshKey {
        username: String,
        private_key: PathBuf,
        passphrase: Option<String>,
    },
}

impl Drop for StoredAuth {
    fn drop(&mut self) {
        match self {
            Self::Password { username, password } => {
                username.zeroize();
                password.zeroize();
            }
            Self::SshKey {
                username,
                passphrase,
                ..
            } => {
                username.zeroize();
                if let Some(secret) = passphrase.as_mut() {
                    secret.zeroize();
                }
            }
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
struct CompatEnvelope {
    url: String,
    auth: Option<StoredAuth>,
    tls_ca_pem: Option<Vec<u8>>,
    ssh_known_hosts: Option<PathBuf>,
    timeout_ms: Option<u64>,
}

impl Drop for CompatEnvelope {
    fn drop(&mut self) {
        self.url.zeroize();
    }
}

impl CompatEnvelope {
    fn from_parts(url: String, context: &CompatibilityContext) -> Self {
        let auth = context.authentication.as_ref().map(|auth| match auth {
            Authentication::Password { username, password } => StoredAuth::Password {
                username: username.clone(),
                password: password.expose_secret().to_owned(),
            },
            Authentication::SshKey {
                username,
                private_key,
                passphrase,
            } => StoredAuth::SshKey {
                username: username.clone(),
                private_key: private_key.clone(),
                passphrase: passphrase
                    .as_ref()
                    .map(|secret| secret.expose_secret().to_owned()),
            },
        });
        Self {
            url,
            auth,
            tls_ca_pem: context.tls_ca_pem.clone(),
            ssh_known_hosts: context.ssh_known_hosts.clone(),
            timeout_ms: context
                .timeout
                .map(|duration| u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)),
        }
    }

    fn into_parts(self) -> (String, CompatibilityContext) {
        let url = self.url.clone();
        let authentication = self.auth.as_ref().map(|auth| match auth {
            StoredAuth::Password { username, password } => Authentication::Password {
                username: username.clone(),
                password: CredentialSecret::new(password.clone()),
            },
            StoredAuth::SshKey {
                username,
                private_key,
                passphrase,
            } => Authentication::SshKey {
                username: username.clone(),
                private_key: private_key.clone(),
                passphrase: passphrase.clone().map(CredentialSecret::new),
            },
        });
        let context = CompatibilityContext {
            authentication,
            tls_ca_pem: self.tls_ca_pem.clone(),
            ssh_known_hosts: self.ssh_known_hosts.clone(),
            timeout: self.timeout_ms.map(Duration::from_millis),
        };
        (url, context)
    }
}

pub(crate) struct CompatCredentialStore {
    secrets_dir: Option<PathBuf>,
    memory: Mutex<HashMap<String, CompatEnvelope>>,
}

impl CompatCredentialStore {
    pub(crate) fn for_state_path(state_path: Option<&Path>) -> Self {
        let secrets_dir = state_path
            .and_then(Path::parent)
            .filter(|parent| !parent.as_os_str().is_empty())
            .map(|parent| parent.join("compat-secrets"));
        Self {
            secrets_dir,
            memory: Mutex::new(HashMap::new()),
        }
    }

    fn secret_path(&self, credential_ref: &str) -> io::Result<Option<PathBuf>> {
        let parsed = Uuid::parse_str(credential_ref)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "invalid credential ref"))?;
        if parsed.to_string() != credential_ref {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid credential ref",
            ));
        }
        Ok(self
            .secrets_dir
            .as_ref()
            .map(|dir| dir.join(format!("{credential_ref}.bin"))))
    }

    pub(crate) fn store(
        &self,
        url: String,
        context: &CompatibilityContext,
    ) -> Result<String, String> {
        let id = Uuid::new_v4().to_string();
        let envelope = CompatEnvelope::from_parts(url, context);
        if let Some(path) = self
            .secret_path(&id)
            .map_err(|err| format!("compat.storage_unavailable: {err}"))?
        {
            let serialized = Zeroizing::new(
                serde_json::to_vec(&envelope)
                    .map_err(|_| "compat.invalid_credential".to_string())?,
            );
            if serialized.len() > MAX_COMPATIBILITY_CREDENTIAL_BYTES {
                return Err("compat.credential_too_large".into());
            }
            match fetchpath_browser_inbox::protect_with_entropy(&serialized, COMPAT_DPAPI_ENTROPY) {
                Ok(sealed) => {
                    if let Some(parent) = path.parent() {
                        fs::create_dir_all(parent)
                            .map_err(|err| format!("compat.storage_unavailable: {err}"))?;
                    }
                    let mut file = OpenOptions::new()
                        .write(true)
                        .create_new(true)
                        .open(&path)
                        .map_err(|err| format!("compat.storage_unavailable: {err}"))?;
                    if let Err(err) = file.write_all(&sealed).and_then(|_| file.sync_all()) {
                        drop(file);
                        let _ = fs::remove_file(&path);
                        return Err(format!("compat.storage_unavailable: {err}"));
                    }
                    return Ok(id);
                }
                Err(err) if err.kind() == io::ErrorKind::Unsupported => {
                    // Non-Windows fallback: never write plaintext to disk; keep in memory only.
                }
                Err(err) => {
                    return Err(format!("compat.storage_unavailable: {err}"));
                }
            }
        }
        self.memory
            .lock()
            .expect("compat credentials poisoned")
            .insert(id.clone(), envelope);
        Ok(id)
    }

    pub(crate) fn load(&self, credential_ref: &str) -> io::Result<(String, CompatibilityContext)> {
        let path = self.secret_path(credential_ref)?;
        if let Some(entry) = self
            .memory
            .lock()
            .expect("compat credentials poisoned")
            .get(credential_ref)
            .cloned()
        {
            return Ok(entry.into_parts());
        }
        let Some(path) = path else {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "credential reference not found",
            ));
        };
        let sealed = fs::read(&path)?;
        let plaintext = Zeroizing::new(fetchpath_browser_inbox::unprotect_with_entropy(
            &sealed,
            COMPAT_DPAPI_ENTROPY,
        )?);
        let envelope: CompatEnvelope = serde_json::from_slice(&plaintext)
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
        Ok(envelope.into_parts())
    }

    pub(crate) fn remove(&self, credential_ref: &str) -> io::Result<()> {
        let path = self.secret_path(credential_ref)?;
        self.memory
            .lock()
            .expect("compat credentials poisoned")
            .remove(credential_ref);
        if let Some(path) = path {
            match fs::remove_file(path) {
                Ok(()) => {}
                Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                Err(err) => return Err(err),
            }
        }
        Ok(())
    }

    /// A fresh engine can only recover credentials referenced by committed jobs.
    pub(crate) fn prune_unbound(&self, bound: &HashSet<&str>) {
        let Some(entries) = self
            .secrets_dir
            .as_ref()
            .and_then(|dir| fs::read_dir(dir).ok())
        else {
            return;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            if let Some(id) = name.to_str().and_then(|name| name.strip_suffix(".bin"))
                && !bound.contains(id)
                && entry.file_type().is_ok_and(|kind| kind.is_file())
            {
                let _ = self.remove(id);
            }
        }
    }
}
