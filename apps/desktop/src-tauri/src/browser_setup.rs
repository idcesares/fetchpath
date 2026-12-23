//! What Settings shows about browser capture (FP-036).
//!
//! The installer registers the native-messaging host for Chrome, Edge and
//! Firefox and ships an unpacked copy of the extension. This module only
//! reports that state and opens the extension folder; it never writes the
//! registry, so a development build shows "not registered" honestly rather
//! than registering itself.
//!
//! The registry is read through `reg.exe` so this needs no unsafe FFI. `reg`
//! prints type names such as `REG_SZ` untranslated on every Windows locale.

use fetchpath_protocol::launch::EngineHome;
use serde::Serialize;
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::UNIX_EPOCH;

const HOST: &str = "com.fetchpath.browser";

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Connection {
    browser: &'static str,
    checked_at: u64,
    needs_reload: bool,
}

fn receipt_path(dir: &Path, browser: &str) -> Option<PathBuf> {
    match browser {
        "Chrome" => Some(dir.join("chrome.probe")),
        "Edge" => Some(dir.join("edge.probe")),
        _ => None,
    }
}

fn valid_revision(revision: &str) -> bool {
    revision.len() == 16 && revision.bytes().all(|b| b.is_ascii_hexdigit())
}

// Advisory only. A probe must never start the engine, grant access or affect
// capture. Store only the latest bundle revision per browser and use its mtime.
pub fn record_probe(browser: &str, revision: &str) {
    if let Ok(home) = EngineHome::from_env() {
        let _ = write_probe(home.dir(), browser, revision);
    }
}

fn write_probe(dir: &Path, browser: &str, revision: &str) -> std::io::Result<()> {
    let Some(path) = receipt_path(dir, browser).filter(|_| valid_revision(revision)) else {
        return Ok(());
    };
    fs::create_dir_all(dir)?;
    let mut file = tempfile::NamedTempFile::new_in(dir)?;
    file.write_all(revision.as_bytes())?;
    file.persist(path)?;
    Ok(())
}

fn read_probe(dir: &Path, browser: &'static str, revision: &str) -> Option<Connection> {
    let file = fs::File::open(receipt_path(dir, browser)?).ok()?;
    let modified = file.metadata().ok()?.modified().ok()?;
    let mut loaded = String::new();
    file.take(17).read_to_string(&mut loaded).ok()?;
    if !valid_revision(&loaded) {
        return None;
    }
    Some(Connection {
        browser,
        checked_at: modified.duration_since(UNIX_EPOCH).ok()?.as_millis() as u64,
        needs_reload: loaded != revision,
    })
}

pub fn connections(resource_dir: Option<&Path>) -> Vec<Connection> {
    let manifest = resource_dir
        .and_then(|dir| fs::read(dir.join("browser-extension/manifest.json")).ok())
        .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok());
    let revision = manifest
        .as_ref()
        .and_then(|json| json["version_name"].as_str())
        .and_then(|name| name.rsplit_once(" + "))
        .map(|(_, revision)| revision)
        .filter(|revision| valid_revision(revision));
    let (Some(revision), Ok(home)) = (revision, EngineHome::from_env()) else {
        return Vec::new();
    };
    ["Chrome", "Edge"]
        .into_iter()
        .filter_map(|browser| read_probe(home.dir(), browser, revision))
        .collect()
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserRegistration {
    pub browser: &'static str,
    /// True when the per-user key names a host manifest that exists on disk.
    pub registered: bool,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserSetupStatus {
    /// The unpacked extension shipped with this install, when present.
    pub extension_dir: Option<String>,
    pub browsers: Vec<BrowserRegistration>,
}

pub fn status(resource_dir: Option<&Path>) -> BrowserSetupStatus {
    let extension_dir = resource_dir
        .map(|dir| dir.join("browser-extension"))
        .filter(|dir| dir.join("manifest.json").is_file())
        .map(|dir| dir.display().to_string());
    let browsers = [
        ("Chrome", r"Software\Google\Chrome\NativeMessagingHosts"),
        ("Edge", r"Software\Microsoft\Edge\NativeMessagingHosts"),
        ("Firefox", r"Software\Mozilla\NativeMessagingHosts"),
    ]
    .into_iter()
    .map(|(browser, base)| BrowserRegistration {
        browser,
        registered: registered_manifest(&format!(r"HKCU\{base}\{HOST}")).is_some(),
    })
    .collect();
    BrowserSetupStatus {
        extension_dir,
        browsers,
    }
}

pub fn reveal_extension_folder(resource_dir: Option<&Path>) -> Result<(), String> {
    let dir = status(resource_dir)
        .extension_dir
        .map(PathBuf::from)
        .ok_or("The browser extension is included with installed copies of Fetchpath only.")?;
    Command::new("explorer.exe")
        .arg(&dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map(|_| ())
        .map_err(|error| format!("Could not open the folder: {error}"))
}

/// Select the installed folder itself for dragging onto the extensions page.
/// The browser always controls installation and permissions.
pub fn connect_browser(browser: &str, resource_dir: Option<&Path>) -> Result<(), String> {
    let (exe, address) = match browser {
        "Chrome" => ("chrome.exe", "chrome://extensions"),
        "Edge" => ("msedge.exe", "edge://extensions"),
        _ => return Err("Fetchpath connects Chrome and Edge only.".into()),
    };
    let program = ["HKCU", "HKLM"]
        .into_iter()
        .find_map(|root| {
            registry_default(&format!(
                r"{root}\Software\Microsoft\Windows\CurrentVersion\App Paths\{exe}"
            ))
        })
        .or_else(|| {
            // Edge keeps no App Paths entry on some installs.
            let folder = if browser == "Edge" {
                r"Microsoft\Edge"
            } else {
                r"Google\Chrome"
            };
            ["ProgramFiles(x86)", "ProgramFiles", "LocalAppData"]
                .into_iter()
                .filter_map(std::env::var_os)
                .map(|base| {
                    PathBuf::from(base)
                        .join(folder)
                        .join("Application")
                        .join(exe)
                })
                .find(|path| path.is_file())
        })
        .ok_or_else(|| format!("{browser} does not seem to be installed."))?;
    let dir = resource_dir
        .map(|dir| dir.join("browser-extension"))
        .filter(|dir| dir.join("manifest.json").is_file())
        .ok_or("Install Browser integration in Fetchpath Setup first.")?;
    Command::new(program)
        .arg(address)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|error| format!("Could not open {browser}: {error}"))?;
    Command::new("explorer.exe")
        .arg("/select,")
        .arg(dir)
        .spawn()
        .map(|_| ())
        .map_err(|error| format!("Could not select the extension folder: {error}"))
}

fn registered_manifest(key: &str) -> Option<PathBuf> {
    registry_default(key)
}

/// The default value of `key` when it names a file that exists.
fn registry_default(key: &str) -> Option<PathBuf> {
    use std::os::windows::process::CommandExt;
    let output = Command::new("reg.exe")
        .args(["query", key, "/ve"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        // CREATE_NO_WINDOW: no console flash each time Settings opens.
        .creation_flags(0x0800_0000)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    parse_default_value(&String::from_utf8_lossy(&output.stdout))
        .map(PathBuf::from)
        .filter(|path| path.is_file())
}

/// Pulls the default value's data out of `reg query KEY /ve` output.
fn parse_default_value(output: &str) -> Option<String> {
    output.lines().find_map(|line| {
        let (_, data) = line.split_once("REG_SZ")?;
        let data = data.trim();
        (!data.is_empty()).then(|| data.to_owned())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probes_are_bounded_per_browser_and_detect_changed_assets() {
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path();
        let old = "0123456789abcdef";
        let new = "abcdeffedcba1234";
        write_probe(dir, "../Chrome", old).unwrap();
        write_probe(dir, "Chrome", "bad revision").unwrap();
        assert_eq!(fs::read_dir(dir).unwrap().count(), 0);
        write_probe(dir, "Chrome", old).unwrap();
        assert!(read_probe(dir, "Edge", old).is_none());
        assert!(read_probe(dir, "Chrome", new).unwrap().needs_reload);
        write_probe(dir, "Chrome", new).unwrap();
        let probe = read_probe(dir, "Chrome", new).unwrap();
        assert!(!probe.needs_reload && probe.checked_at > 0);
        fs::write(dir.join("chrome.probe"), old.repeat(2)).unwrap();
        assert!(read_probe(dir, "Chrome", old).is_none());
    }

    #[test]
    fn the_default_value_is_read_from_reg_output() {
        let output = "\r\nHKEY_CURRENT_USER\\Software\\Google\\Chrome\\NativeMessagingHosts\\com.fetchpath.browser\r\n    (Padrão)    REG_SZ    C:\\Users\\a b\\AppData\\Local\\Fetchpath\\com.fetchpath.browser.chromium.json\r\n\r\n";
        assert_eq!(
            parse_default_value(output).as_deref(),
            Some(r"C:\Users\a b\AppData\Local\Fetchpath\com.fetchpath.browser.chromium.json")
        );
    }

    #[test]
    fn an_empty_or_missing_value_is_not_a_registration() {
        assert_eq!(parse_default_value("    (Default)    REG_SZ    \r\n"), None);
        assert_eq!(parse_default_value("ERROR: not found"), None);
    }

    #[test]
    fn a_missing_resource_folder_reports_no_extension() {
        let status = status(Some(Path::new(r"C:\definitely\not\here")));
        assert!(status.extension_dir.is_none());
        assert_eq!(status.browsers.len(), 3);
    }
}
