use sha2::{Digest, Sha256};
use std::fs;

// Chrome caches the loaded manifest. Label it with the bundled files' revision
// so Settings can spot a worker still using an earlier build of the same version.
fn stage_extension_manifest() {
    let config: serde_json::Value =
        serde_json::from_slice(&fs::read("tauri.conf.json").unwrap()).unwrap();
    let mut digest = Sha256::new();
    let mut manifest = None;
    for (source, destination) in config["bundle"]["resources"].as_object().unwrap() {
        let target = destination.as_str().unwrap();
        if !target.starts_with("browser-extension/") {
            continue;
        }
        let source = if target == "browser-extension/manifest.json" {
            "../../../extensions/browser/manifest.chromium.json"
        } else {
            source.as_str()
        };
        println!("cargo:rerun-if-changed={source}");
        let bytes = fs::read(source).unwrap_or_else(|err| panic!("{source}: {err}"));
        digest.update(target);
        digest.update(Sha256::digest(&bytes));
        if target == "browser-extension/manifest.json" {
            manifest = Some(serde_json::from_slice::<serde_json::Value>(&bytes).unwrap());
        }
    }
    let mut manifest = manifest.expect("missing Chromium manifest resource");
    let revision = format!("{:x}", digest.finalize());
    let version = manifest["version"].as_str().unwrap();
    manifest["version_name"] = format!("{version} + {}", &revision[..16]).into();
    let path = "binaries/manifest.chromium.json";
    let bytes = serde_json::to_vec_pretty(&manifest).unwrap();
    if fs::read(path).ok().as_ref() != Some(&bytes) {
        fs::create_dir_all("binaries").unwrap();
        fs::write(path, bytes).unwrap();
    }
}

fn main() {
    stage_extension_manifest();
    tauri_build::build()
}
