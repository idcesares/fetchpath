//! Local-user intake for FTP, FTPS, and SFTP credentials.

use crate::{client, download};
use fetchpath_protocol::ProtocolError;
use fetchpath_protocol::model::SealedCompatibilityCredential;
use fetchpath_session::browser_inbox::{
    CompatibilityAuthentication, seal_compatibility_credential,
};
use std::fs::File;
use std::io::{self, BufRead, IsTerminal, Read};
use std::path::{Path, PathBuf};
use zeroize::Zeroizing;

pub(crate) const FLAGS: &[&str] = &[
    "--username",
    "--password-stdin",
    "--private-key",
    "--passphrase-prompt",
    "--ca-bundle",
    "--known-hosts",
];

pub(crate) fn scheme(link: &str) -> Option<&'static str> {
    let (scheme, _) = link.trim().split_once(':')?;
    ["ftp", "ftps", "sftp"]
        .into_iter()
        .find(|candidate| scheme.eq_ignore_ascii_case(candidate))
}

pub(crate) fn reject_secret_args(args: &[String]) -> Result<(), &'static str> {
    for arg in args {
        let flag = option_label(arg);
        if matches!(flag, "-p" | "-P" | "-u" | "--password" | "--passphrase")
            || (arg != flag && matches!(flag, "--password-stdin" | "--passphrase-prompt"))
        {
            return Err(
                "Do not put a password or passphrase in an argument. Use the hidden prompt or --password-stdin.",
            );
        }
        let value = arg
            .split_once('=')
            .filter(|(flag, _)| flag.starts_with('-'))
            .map_or(arg.as_str(), |(_, value)| value);
        reject_userinfo(value)?;
    }
    Ok(())
}

/// Display an option name without any attached argument.
pub(crate) fn option_label(arg: &str) -> &str {
    if !arg.starts_with('-') {
        return arg;
    }
    let flag = arg.split_once('=').map_or(arg, |(flag, _)| flag);
    if flag.starts_with("--") {
        return flag;
    }
    &flag[..flag
        .char_indices()
        .nth(2)
        .map_or(flag.len(), |(end, _)| end)]
}

pub(crate) fn reject_userinfo(link: &str) -> Result<(), &'static str> {
    let link = link.trim();
    let parsed = url::Url::parse(link);
    let authority_has_userinfo = link.split_once("://").is_some_and(|(_, rest)| {
        rest.split(['/', '?', '#'])
            .next()
            .is_some_and(|authority| authority.contains('@'))
            // An unencoded `/`, `?` or `#` in a password hides the `@` from the
            // authority split and makes the URL unparseable; refuse it too.
            || (parsed.is_err() && rest.contains('@'))
    });
    // The URL parser also catches credentials in normalized URLs, including
    // HTTP URLs with backslashes or extra slashes in the authority separator.
    if authority_has_userinfo
        || parsed.is_ok_and(|url| !url.username().is_empty() || url.password().is_some())
    {
        return Err(
            "Links must omit URL userinfo. For FTP, FTPS, or SFTP, use --username and the supported credential options.",
        );
    }
    Ok(())
}

#[derive(Default)]
pub(crate) struct Options {
    pub username: Option<String>,
    pub password_stdin: bool,
    pub private_key: Option<PathBuf>,
    pub passphrase_prompt: bool,
    pub ca_bundle: Option<PathBuf>,
    pub known_hosts: Option<PathBuf>,
}

impl Options {
    pub fn supplied(&self) -> bool {
        self.username.is_some()
            || self.password_stdin
            || self.private_key.is_some()
            || self.passphrase_prompt
            || self.ca_bundle.is_some()
            || self.known_hosts.is_some()
    }

    pub fn validate(&self, link: &str, protocol: &str) -> Result<(), &'static str> {
        let link = link.trim();
        if !link
            .split_once("://")
            .is_some_and(|(scheme, _)| scheme == protocol)
            || !url::Url::parse(link).is_ok_and(|url| {
                url.has_host() && url.query().is_none() && url.fragment().is_none()
            })
        {
            return Err(
                "Use an FTP, FTPS, or SFTP URL with a host and without a query or fragment.",
            );
        }
        if protocol == "sftp" {
            if self.known_hosts.is_none() {
                return Err("SFTP requires --known-hosts FILE to verify the server's host key.");
            }
            if self.username.is_none() {
                return Err("SFTP requires --username and password or private-key authentication.");
            }
        } else if self.known_hosts.is_some() || self.private_key.is_some() {
            return Err("--known-hosts and --private-key are for SFTP.");
        }
        if self.ca_bundle.is_some() && protocol != "ftps" {
            return Err("--ca-bundle is for FTPS.");
        }
        if self.passphrase_prompt && self.private_key.is_none() {
            return Err("--passphrase-prompt requires --private-key FILE.");
        }
        if self.password_stdin && (self.username.is_none() || self.private_key.is_some()) {
            return Err(
                "--password-stdin requires --username and cannot be used with --private-key.",
            );
        }
        if self
            .username
            .as_deref()
            .is_some_and(|name| name.trim().is_empty())
        {
            return Err("--username needs a nonempty name.");
        }
        for (path, message) in [
            (
                &self.private_key,
                "--private-key needs the path to a readable key file.",
            ),
            (
                &self.ca_bundle,
                "--ca-bundle needs the path to a readable PEM file.",
            ),
            (
                &self.known_hosts,
                "--known-hosts needs the path to a readable known_hosts file.",
            ),
        ] {
            if path.as_ref().is_some_and(|path| !path.is_file()) {
                return Err(message);
            }
        }
        Ok(())
    }

    pub fn seal(&self, link: &str) -> Result<SealedCompatibilityCredential, ProtocolError> {
        let private_key = absolute_file(self.private_key.as_deref())?;
        let known_hosts = absolute_file(self.known_hosts.as_deref())?;
        let ca = self.ca_bundle.as_deref().map(read_ca_bundle).transpose()?;
        let secret = if self.passphrase_prompt {
            Some(read_secret("Private key passphrase:", false)?)
        } else if self.username.is_some() && private_key.is_none() {
            if scheme(link) == Some("ftp") {
                eprintln!("fetchpath: warning: plain FTP sends your password unencrypted.");
            }
            Some(read_secret("Password:", self.password_stdin)?)
        } else {
            None
        };
        let auth = match (self.username.as_deref(), private_key.as_deref()) {
            (Some(username), Some(private_key)) => Some(CompatibilityAuthentication::SshKey {
                username,
                private_key,
                passphrase: secret.as_deref().map(String::as_str),
            }),
            (Some(username), None) => Some(CompatibilityAuthentication::Password {
                username,
                password: secret.as_deref().expect("password read"),
            }),
            (None, _) => None,
        };
        let sealed =
            seal_compatibility_credential(link.trim(), auth, ca.as_deref(), known_hosts.as_deref());
        drop(secret);
        sealed.map(SealedCompatibilityCredential::new).map_err(|_| {
            client::input_error("Could not seal the compatibility credential on this computer.")
        })
    }
}

fn absolute_file(path: Option<&Path>) -> Result<Option<PathBuf>, ProtocolError> {
    path.map(|path| {
        let path = download::absolute(path)
            .map_err(|_| client::input_error("Use a valid credential file path."))?;
        if !path.is_file() {
            return Err(client::input_error("Use a readable credential file path."));
        }
        Ok(path)
    })
    .transpose()
}

fn read_ca_bundle(path: &Path) -> Result<Vec<u8>, ProtocolError> {
    const MAX_CA_BYTES: u64 = 128 * 1024;
    let wrong = || client::input_error("Use a readable FTPS CA bundle of at most 128 KiB.");
    let file = File::open(path).map_err(|_| wrong())?;
    if !file.metadata().map_err(|_| wrong())?.is_file() {
        return Err(wrong());
    }
    let mut bytes = Vec::new();
    file.take(MAX_CA_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| wrong())?;
    if bytes.is_empty() || bytes.len() as u64 > MAX_CA_BYTES {
        return Err(wrong());
    }
    Ok(bytes)
}

fn read_secret(prompt: &str, from_pipe: bool) -> Result<Zeroizing<String>, ProtocolError> {
    // Preallocate enough for the full bounded read, including a line ending.
    const MAX_READ: usize = 8194;
    let stdin = io::stdin();
    let error =
        || client::input_error("The credential input could not be read (maximum 8192 bytes).");
    // We clear our buffers, but std's stdin and the console may retain copies.
    let mut secret = Zeroizing::new(String::with_capacity(MAX_READ));
    if from_pipe {
        if stdin.is_terminal() {
            return Err(client::input_error(
                "--password-stdin requires redirected input.",
            ));
        }
        let read = stdin.lock().take(MAX_READ as u64).read_line(&mut secret);
        if client::interrupted() {
            return Err(client::interrupt_error());
        }
        if read.map_err(|_| error())? == 0 {
            return Err(error());
        }
    } else {
        if !stdin.is_terminal() {
            return Err(client::input_error(
                "A hidden prompt needs a console. For a password, redirect input with --password-stdin.",
            ));
        }
        let guard = crate::sharing::disable_console_echo()
            .ok_or_else(|| client::input_error("Could not turn off console echo."))?;
        eprintln!("{prompt}");
        let mut wide = Zeroizing::new(vec![0u16; MAX_READ]);
        let read = read_console_line(&mut wide);
        drop(guard);
        eprintln!();
        let read = read?;
        for ch in char::decode_utf16(wide[..read].iter().copied()) {
            let ch = ch.map_err(|_| error())?;
            if secret.len() + ch.len_utf8() > MAX_READ {
                return Err(error());
            }
            secret.push(ch);
        }
    }
    if secret.ends_with('\n') {
        secret.pop();
        if secret.ends_with('\r') {
            secret.pop();
        }
    }
    if secret.len() > 8192 {
        return Err(error());
    }
    Ok(secret)
}

#[cfg(not(windows))]
fn read_console_line(_buffer: &mut [u16]) -> Result<usize, ProtocolError> {
    Err(client::input_error(
        "A hidden prompt needs a Windows console. For a password, redirect input with --password-stdin.",
    ))
}

#[cfg(windows)]
fn read_console_line(buffer: &mut [u16]) -> Result<usize, ProtocolError> {
    use windows_sys::Win32::Foundation::{ERROR_OPERATION_ABORTED, GetLastError, SetLastError};
    use windows_sys::Win32::System::Console::{
        CONSOLE_READCONSOLE_CONTROL, GetStdHandle, ReadConsoleW, STD_INPUT_HANDLE,
    };

    if client::interrupted() {
        return Err(client::interrupt_error());
    }
    let mut read = 0;
    let mut control = CONSOLE_READCONSOLE_CONTROL {
        nLength: size_of::<CONSOLE_READCONSOLE_CONTROL>() as u32,
        nInitialChars: 0,
        dwCtrlWakeupMask: 1 << 0x1a, // Ctrl+Z, the console's EOF character
        dwControlKeyState: 0,
    };
    // Rust's Windows stdin retries the aborted console read on Ctrl+C. Read
    // once so cancellation restores echo and returns without waiting for Enter.
    // SAFETY: the buffer, count and control pointers are valid for the call.
    let (ok, error) = unsafe {
        let handle = GetStdHandle(STD_INPUT_HANDLE);
        SetLastError(0);
        let ok = ReadConsoleW(
            handle,
            buffer.as_mut_ptr().cast(),
            buffer.len() as u32,
            &mut read,
            &raw mut control,
        );
        (ok, GetLastError())
    };
    if error == ERROR_OPERATION_ABORTED || client::interrupted() {
        return Err(client::interrupt_error());
    }
    let mut read = read as usize;
    if read > 0 && buffer[read - 1] == 0x1a {
        read -= 1;
    }
    if ok == 0 || read == 0 {
        return Err(client::input_error(
            "The credential input could not be read.",
        ));
    }
    Ok(read)
}
