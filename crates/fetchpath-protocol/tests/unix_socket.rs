//! The engine transport on Unix (FP-133): a socket in a private run folder,
//! a peer-uid check on every connection, and the unchanged handshake.
#![cfg(unix)]

use fetchpath_protocol::pipe::auth::EngineSecret;
use fetchpath_protocol::pipe::{
    Limits, PipeClient, PipeListener, PipeName, endpoint, file_security_sddl, run_dir,
};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::Path;
use std::thread;
use std::time::Duration;

fn my_uid(home: &Path) -> u32 {
    std::fs::metadata(home).unwrap().uid()
}

fn mode(path: &Path) -> u32 {
    std::fs::symlink_metadata(path).unwrap().mode() & 0o7777
}

/// A data folder inside a fresh temporary folder, created by the code under
/// test the way the engine creates it.
fn home() -> (tempfile::TempDir, std::path::PathBuf) {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("state");
    fetchpath_protocol::pipe::ensure_private_dir(&home).unwrap();
    (root, home)
}

#[test]
fn a_client_reaches_the_engine_through_its_published_socket() {
    let (_root, home) = home();
    let secret_path = home.join("engine-secret-v1.bin");
    let secret = EngineSecret::load_or_create(&secret_path, "").unwrap();
    let again = EngineSecret::load(&secret_path).unwrap();
    let name = PipeName::fresh_for(&home).unwrap();
    let mut listener = PipeListener::bind(&name, secret, Limits::default()).unwrap();
    endpoint::publish(&home.join("engine-endpoint-v1"), &name, "").unwrap();

    assert_eq!(mode(&home), 0o700);
    assert_eq!(mode(&run_dir(&home)), 0o700);
    assert_eq!(mode(&secret_path), 0o600);
    assert_eq!(mode(Path::new(name.as_str())), 0o600);
    assert_eq!(mode(&home.join("engine-endpoint-v1")), 0o600);
    assert!(listener.security_sddl().unwrap().ends_with("mode=600"));
    assert!(
        file_security_sddl(&secret_path)
            .unwrap()
            .starts_with(&format!("uid={}", my_uid(&home)))
    );

    let server = thread::spawn(move || {
        let pending = listener
            .accept(Some(Duration::from_secs(10)))
            .unwrap()
            .expect("a client connected");
        pending
            .authenticate()
            .map(|_| ())
            .map_err(|e| e.code.to_string())
    });
    let found = endpoint::read(&home.join("engine-endpoint-v1")).unwrap();
    assert_eq!(found, name);
    let client = PipeClient::connect(&found, &again, Limits::default(), Duration::from_secs(5));
    assert!(client.is_ok(), "{:?}", client.err().map(|e| e.message));
    assert_eq!(server.join().unwrap(), Ok(()));
}

#[test]
fn a_peer_running_as_another_user_is_turned_away_before_the_handshake() {
    let (_root, home) = home();
    let secret = EngineSecret::random().unwrap();
    let client_secret = EngineSecret::from_bytes([0; 32]);
    let name = PipeName::fresh_for(&home).unwrap();
    let mut listener = PipeListener::bind(&name, secret, Limits::default()).unwrap();
    let stranger = my_uid(&home).wrapping_add(1);
    let server = thread::spawn(move || {
        listener
            .accept_for_uid(Some(Duration::from_secs(2)), stranger)
            .map(|pending| pending.is_some())
            .map_err(|e| e.code.to_string())
    });
    let client = PipeClient::connect(
        &name,
        &client_secret,
        Limits::default(),
        Duration::from_secs(5),
    );
    let Err(error) = client else {
        panic!("the engine hung up on a stranger");
    };
    assert_eq!(
        error.code.as_str(),
        "contract.connection_lost",
        "{}",
        error.message
    );
    // The stranger never became a pending connection.
    assert_eq!(server.join().unwrap(), Ok(false));
}

#[test]
fn a_run_folder_other_users_can_enter_is_refused() {
    let (_root, home) = home();
    let run = run_dir(&home);
    std::fs::create_dir(&run).unwrap();
    std::fs::set_permissions(&run, std::fs::Permissions::from_mode(0o755)).unwrap();
    let name = PipeName::fresh_for(&home).unwrap();
    let Err(error) = PipeListener::bind(&name, EngineSecret::random().unwrap(), Limits::default())
    else {
        panic!("a shared run folder is refused");
    };
    assert!(error.message.contains("other users"), "{}", error.message);
    assert!(!Path::new(name.as_str()).exists());
}

#[test]
fn an_endpoint_naming_a_socket_outside_the_run_folder_is_refused() {
    let (_root, home) = home();
    let record = home.join("engine-endpoint-v1");
    let elsewhere = format!(
        "/tmp/fetchpath-engine-v1-{}.sock",
        "0123456789abcdef0123456789abcdef"
    );
    let inside_bad_name = run_dir(&home).join("other.sock");
    for forged in [elsewhere, inside_bad_name.to_string_lossy().into_owned()] {
        std::fs::write(&record, &forged).unwrap();
        let Err(error) = endpoint::read(&record) else {
            panic!("forged endpoint refused");
        };
        assert_eq!(error.code.as_str(), "contract.engine_unavailable");
    }
}

#[test]
fn a_secret_other_users_can_read_is_refused() {
    let (_root, home) = home();
    let path = home.join("engine-secret-v1.bin");
    EngineSecret::load_or_create(&path, "").unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
    let Err(error) = EngineSecret::load(&path) else {
        panic!("shared secret refused");
    };
    assert_eq!(error.code.as_str(), "auth.engine_secret_unreadable");
    let Err(error) = EngineSecret::load_or_create(&path, "") else {
        panic!("not replaced either");
    };
    assert_eq!(error.code.as_str(), "auth.engine_secret_unreadable");
}
