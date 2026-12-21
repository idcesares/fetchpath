//! Local FTP, FTPS, and SFTP integration tests through `fetchpath-session`
//! (`Session` + `Engine` + `InProcessClient`, FP-154):
//! - explicit `CredentialRef` auth (never persisted in plaintext or logs)
//! - resumable checkpoints across disconnect / pause-resume
//! - strict FTPS TLS verification (untrusted rejected, trusted CA accepted)
//! - fail-closed SFTP `known_hosts` verification
//! - cancellation mid-transfer
//! - principal isolation (agents & devices cannot use `CredentialRef`)

use fetchpath_protocol::command::{
    Command, CommandEnvelope, ConflictPolicy, DestinationIntent, JobFilter, JobInput, JobRequest,
};
use fetchpath_protocol::message::CommandResult;
use fetchpath_protocol::model::JobState;
use fetchpath_protocol::model::SealedCompatibilityCredential;
use fetchpath_protocol::principal::{AgentName, DeviceId, Principal};
use fetchpath_protocol::{ClientId, CredentialRef, EngineClient, SensitiveUrl};
use fetchpath_session::engine::{Engine, InProcessClient};
use fetchpath_session::{Authentication, CompatibilityContext, CredentialSecret, Session};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

fn fixture_session(path: PathBuf) -> Arc<Session> {
    let session = Session::load_with_browser(path, 3, None).unwrap();
    let mut settings = session.settings();
    settings.disk_reserve_bytes = 1;
    settings.auto_retry = false;
    session.update_settings(settings).unwrap();
    Arc::new(session)
}

fn sha256_hex(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn wait_until_settled(
    client: &InProcessClient,
    job_id: &fetchpath_protocol::JobId,
    timeout: Duration,
) -> fetchpath_protocol::JobSnapshot {
    let deadline = Instant::now() + timeout;
    loop {
        let result = client
            .send(
                &ClientId::random(),
                Command::GetJob {
                    job_id: job_id.clone(),
                },
            )
            .unwrap();
        let CommandResult::Job { job } = result else {
            panic!("unexpected result: {result:?}");
        };
        if job.state.is_terminal() || job.state == JobState::Failed {
            return job;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for job {job_id} (last state: {:?}, error: {:?})",
            job.state,
            job.error
        );
        thread::sleep(Duration::from_millis(20));
    }
}

fn create_cred_job(
    credential_ref: CredentialRef,
    destination: &Path,
    expected_sha256: Option<String>,
) -> Command {
    Command::CreateJob {
        request: JobRequest::File {
            input: JobInput::CredentialRef { credential_ref },
            destination: DestinationIntent {
                path: destination.display().to_string(),
                conflict: ConflictPolicy::Ask,
            },
            not_before: None,
            expected_sha256,
        },
    }
}

fn job_of(result: CommandResult) -> fetchpath_protocol::JobSnapshot {
    match result {
        CommandResult::Job { job } | CommandResult::Control { job, .. } => job,
        other => panic!("expected job result, got {other:?}"),
    }
}

fn assert_secret_absent_from_dir(root: &Path, secret: &str) {
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if let Ok(bytes) = std::fs::read(&path) {
                assert!(
                    !bytes.windows(secret.len()).any(|w| w == secret.as_bytes()),
                    "plaintext secret `{secret}` leaked into {}",
                    path.display()
                );
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Minimal local FTP / FTPS server fixture (supports USER/PASS, TYPE, EPSV,
// SIZE, REST, RETR, PBSZ, PROT, QUIT, optional implicit TLS, optional drop)
// ---------------------------------------------------------------------------

struct FtpServerConfig {
    body: Vec<u8>,
    expected_user: String,
    expected_pass: String,
    /// If `Some(n)`, the first `RETR` drops the data socket after `n` bytes.
    drop_first_after: Option<usize>,
    /// Optional delay per 32 KiB chunk (for pause/cancel timing).
    chunk_delay: Duration,
    /// When `Some`, wraps both control and data connections in implicit TLS.
    tls_config: Option<Arc<rustls::ServerConfig>>,
}

struct FtpServerHandle {
    addr: SocketAddr,
    observed_rest_offset: Arc<AtomicU64>,
    retr_count: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
    thread: Option<thread::JoinHandle<()>>,
}

impl Drop for FtpServerHandle {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = TcpStream::connect(self.addr);
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

enum ControlStream {
    Plain(TcpStream),
    Tls(Box<rustls::StreamOwned<rustls::ServerConnection, TcpStream>>),
}

impl Read for ControlStream {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self {
            Self::Plain(s) => s.read(buf),
            Self::Tls(s) => s.read(buf),
        }
    }
}

impl Write for ControlStream {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        match self {
            Self::Plain(s) => s.write(buf),
            Self::Tls(s) => s.write(buf),
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            Self::Plain(s) => s.flush(),
            Self::Tls(s) => s.flush(),
        }
    }
}

fn spawn_ftp_server(config: FtpServerConfig) -> FtpServerHandle {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    listener.set_nonblocking(true).unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let observed_rest = Arc::new(AtomicU64::new(0));
    let retr_count = Arc::new(AtomicUsize::new(0));

    let stop_bg = Arc::clone(&stop);
    let rest_bg = Arc::clone(&observed_rest);
    let retr_bg = Arc::clone(&retr_count);
    let config = Arc::new(config);

    let thread = thread::spawn(move || {
        while !stop_bg.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((stream, _)) => {
                    if stop_bg.load(Ordering::Relaxed) {
                        break;
                    }
                    let cfg = Arc::clone(&config);
                    let rest = Arc::clone(&rest_bg);
                    let retr = Arc::clone(&retr_bg);
                    let stop_conn = Arc::clone(&stop_bg);
                    thread::spawn(move || {
                        let _ = handle_ftp_client(stream, &cfg, &rest, &retr, &stop_conn);
                    });
                }
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
    });

    FtpServerHandle {
        addr,
        observed_rest_offset: observed_rest,
        retr_count,
        stop,
        thread: Some(thread),
    }
}

fn handle_ftp_client(
    stream: TcpStream,
    cfg: &FtpServerConfig,
    observed_rest: &AtomicU64,
    retr_count: &AtomicUsize,
    stop: &AtomicBool,
) -> std::io::Result<()> {
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    stream.set_write_timeout(Some(Duration::from_secs(5)))?;

    let ctrl = match cfg.tls_config.as_ref() {
        Some(tls) => {
            let conn = rustls::ServerConnection::new(Arc::clone(tls))
                .map_err(|err| std::io::Error::other(err.to_string()))?;
            let mut tls_stream = rustls::StreamOwned::new(conn, stream);
            // Complete server TLS handshake before sending 220 greeting.
            while tls_stream.conn.is_handshaking() {
                tls_stream.conn.complete_io(&mut tls_stream.sock)?;
            }
            ControlStream::Tls(Box::new(tls_stream))
        }
        None => ControlStream::Plain(stream),
    };
    let mut reader = BufReader::new(ctrl);
    reader
        .get_mut()
        .write_all(b"220 Fetchpath FTP fixture ready\r\n")?;
    reader.get_mut().flush()?;

    let mut authed = false;
    let mut supplied_user = String::new();
    let mut rest_offset: usize = 0;
    let mut pasv_listener: Option<TcpListener> = None;

    let mut line = String::new();
    while !stop.load(Ordering::Relaxed) {
        line.clear();
        let n = reader.read_line(&mut line)?;
        if n == 0 {
            break;
        }
        let trimmed = line.trim();
        let (cmd, arg) = match trimmed.split_once(' ') {
            Some((c, a)) => (c.to_ascii_uppercase(), a.trim()),
            None => (trimmed.to_ascii_uppercase(), ""),
        };
        let reply = |writer: &mut ControlStream, msg: &str| -> std::io::Result<()> {
            writer.write_all(msg.as_bytes())?;
            writer.flush()
        };
        match cmd.as_str() {
            "USER" => {
                supplied_user = arg.to_owned();
                reply(reader.get_mut(), "331 Password required\r\n")?;
            }
            "PASS" => {
                if supplied_user == cfg.expected_user && arg == cfg.expected_pass {
                    authed = true;
                    reply(reader.get_mut(), "230 Logged in\r\n")?;
                } else {
                    authed = false;
                    reply(reader.get_mut(), "530 Login incorrect\r\n")?;
                }
            }
            "PWD" => reply(reader.get_mut(), "257 \"/\" is current directory\r\n")?,
            "CWD" => reply(reader.get_mut(), "250 Directory changed\r\n")?,
            "TYPE" | "PBSZ" | "PROT" => reply(reader.get_mut(), "200 OK\r\n")?,
            "SIZE" => {
                if !authed {
                    reply(reader.get_mut(), "530 Not logged in\r\n")?;
                } else {
                    reply(reader.get_mut(), &format!("213 {}\r\n", cfg.body.len()))?;
                }
            }
            "EPSV" => {
                if !authed {
                    reply(reader.get_mut(), "530 Not logged in\r\n")?;
                } else {
                    let data_listener = TcpListener::bind("127.0.0.1:0")?;
                    let port = data_listener.local_addr()?.port();
                    pasv_listener = Some(data_listener);
                    reply(
                        reader.get_mut(),
                        &format!("229 Entering Extended Passive Mode (|||{port}|)\r\n"),
                    )?;
                }
            }
            "PASV" => {
                if !authed {
                    reply(reader.get_mut(), "530 Not logged in\r\n")?;
                } else {
                    let data_listener = TcpListener::bind("127.0.0.1:0")?;
                    let port = data_listener.local_addr()?.port();
                    let p1 = port / 256;
                    let p2 = port % 256;
                    pasv_listener = Some(data_listener);
                    reply(
                        reader.get_mut(),
                        &format!("227 Entering Passive Mode (127,0,0,1,{p1},{p2})\r\n"),
                    )?;
                }
            }
            "REST" => {
                if let Ok(offset) = arg.parse::<usize>() {
                    rest_offset = offset.min(cfg.body.len());
                    if rest_offset > 0 {
                        observed_rest.store(rest_offset as u64, Ordering::Relaxed);
                    }
                    reply(
                        reader.get_mut(),
                        &format!("350 Restarting at {rest_offset}\r\n"),
                    )?;
                } else {
                    reply(reader.get_mut(), "501 Invalid offset\r\n")?;
                }
            }
            "RETR" => {
                if !authed {
                    reply(reader.get_mut(), "530 Not logged in\r\n")?;
                    continue;
                }
                let Some(data_listener) = pasv_listener.take() else {
                    reply(reader.get_mut(), "425 Use EPSV/PASV first\r\n")?;
                    continue;
                };
                let attempt = retr_count.fetch_add(1, Ordering::Relaxed);
                reply(reader.get_mut(), "150 Opening binary data connection\r\n")?;
                let (data_tcp, _) = data_listener.accept()?;
                data_tcp.set_write_timeout(Some(Duration::from_secs(5)))?;
                let mut data_stream = match cfg.tls_config.as_ref() {
                    Some(tls) => {
                        let conn = rustls::ServerConnection::new(Arc::clone(tls))
                            .map_err(|err| std::io::Error::other(err.to_string()))?;
                        let mut tls_data = rustls::StreamOwned::new(conn, data_tcp);
                        while tls_data.conn.is_handshaking() {
                            tls_data.conn.complete_io(&mut tls_data.sock)?;
                        }
                        ControlStream::Tls(Box::new(tls_data))
                    }
                    None => ControlStream::Plain(data_tcp),
                };
                let slice = &cfg.body[rest_offset..];
                let drop_limit = if attempt == 0 {
                    cfg.drop_first_after
                } else {
                    None
                };
                let mut sent = 0usize;
                let mut dropped = false;
                for chunk in slice.chunks(32 * 1024) {
                    if stop.load(Ordering::Relaxed) {
                        break;
                    }
                    if let Some(limit) = drop_limit
                        && sent >= limit
                    {
                        dropped = true;
                        break;
                    }
                    let take = drop_limit
                        .map(|limit| chunk.len().min(limit.saturating_sub(sent)))
                        .unwrap_or(chunk.len());
                    if data_stream.write_all(&chunk[..take]).is_err() {
                        dropped = true;
                        break;
                    }
                    let _ = data_stream.flush();
                    sent += take;
                    if !cfg.chunk_delay.is_zero() {
                        thread::sleep(cfg.chunk_delay);
                    }
                }
                if let ControlStream::Tls(ref mut tls_data) = data_stream
                    && !dropped
                {
                    tls_data.conn.send_close_notify();
                    let _ = tls_data.flush();
                }
                drop(data_stream);
                if dropped {
                    let _ = reply(reader.get_mut(), "426 Connection closed prematurely\r\n");
                    break;
                } else {
                    reply(reader.get_mut(), "226 Transfer complete\r\n")?;
                }
            }
            "QUIT" => {
                let _ = reply(reader.get_mut(), "221 Bye\r\n");
                break;
            }
            _ => {
                reply(reader.get_mut(), "502 Command not implemented\r\n")?;
            }
        }
    }
    Ok(())
}

fn build_ftps_tls_material() -> (Arc<rustls::ServerConfig>, Vec<u8>) {
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let mut ca_params = rcgen::CertificateParams::default();
    ca_params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
    let mut ca_dn = rcgen::DistinguishedName::new();
    ca_dn.push(rcgen::DnType::CommonName, "Fetchpath FTPS Fixture CA");
    ca_params.distinguished_name = ca_dn;
    ca_params.key_usages = vec![
        rcgen::KeyUsagePurpose::KeyCertSign,
        rcgen::KeyUsagePurpose::CrlSign,
    ];
    let ca_key = rcgen::KeyPair::generate().unwrap();
    let ca_cert = ca_params.self_signed(&ca_key).unwrap();
    let ca_pem = ca_cert.pem().into_bytes();
    let issuer = rcgen::Issuer::from_params(&ca_params, &ca_key);

    let mut leaf_params = rcgen::CertificateParams::new(vec!["localhost".to_owned()]).unwrap();
    let mut leaf_dn = rcgen::DistinguishedName::new();
    leaf_dn.push(rcgen::DnType::CommonName, "127.0.0.1");
    leaf_params.distinguished_name = leaf_dn;
    leaf_params
        .subject_alt_names
        .push(rcgen::SanType::IpAddress(std::net::IpAddr::V4(
            std::net::Ipv4Addr::LOCALHOST,
        )));
    leaf_params.extended_key_usages = vec![rcgen::ExtendedKeyUsagePurpose::ServerAuth];
    let leaf_key = rcgen::KeyPair::generate().unwrap();
    let leaf_cert = leaf_params.signed_by(&leaf_key, &issuer).unwrap();

    let certs = vec![
        rustls_pki_types::CertificateDer::from(leaf_cert.der().to_vec()),
        rustls_pki_types::CertificateDer::from(ca_cert.der().to_vec()),
    ];
    let key = rustls_pki_types::PrivateKeyDer::try_from(leaf_key.serialize_der()).unwrap();

    let mut server_cfg = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .unwrap();
    server_cfg.session_storage = rustls::server::ServerSessionMemoryCache::new(32);
    (Arc::new(server_cfg), ca_pem)
}

// ---------------------------------------------------------------------------
// Minimal local SSH + SFTP server fixture using russh + russh-sftp
// ---------------------------------------------------------------------------

struct SftpFixtureState {
    body: Vec<u8>,
    expected_user: String,
    expected_pass: String,
    chunk_delay: Duration,
    max_read_offset: AtomicU64,
    first_read_offset_second_open: AtomicU64,
    open_count: AtomicUsize,
    /// `(open sequence, first read offset)` for every opened handle.
    first_reads: std::sync::Mutex<Vec<(usize, u64)>>,
    /// While set, the first open's reads past 64 KiB wait (up to 10 s), so a
    /// pause lands mid-transfer however slow or fast the runner is.
    hold_first_open: std::sync::atomic::AtomicBool,
}

#[derive(Clone)]
struct SftpSubHandler {
    state: Arc<SftpFixtureState>,
    open_seq: usize,
    saw_first_read: bool,
}

impl russh_sftp::server::Handler for SftpSubHandler {
    type Error = russh_sftp::protocol::StatusCode;

    fn unimplemented(&self) -> Self::Error {
        russh_sftp::protocol::StatusCode::OpUnsupported
    }

    async fn stat(
        &mut self,
        id: u32,
        _path: String,
    ) -> Result<russh_sftp::protocol::Attrs, Self::Error> {
        Ok(russh_sftp::protocol::Attrs {
            id,
            attrs: russh_sftp::protocol::FileAttributes {
                size: Some(self.state.body.len() as u64),
                ..Default::default()
            },
        })
    }

    async fn lstat(
        &mut self,
        id: u32,
        path: String,
    ) -> Result<russh_sftp::protocol::Attrs, Self::Error> {
        self.stat(id, path).await
    }

    async fn open(
        &mut self,
        id: u32,
        _filename: String,
        _pflags: russh_sftp::protocol::OpenFlags,
        _attrs: russh_sftp::protocol::FileAttributes,
    ) -> Result<russh_sftp::protocol::Handle, Self::Error> {
        self.open_seq = self.state.open_count.fetch_add(1, Ordering::Relaxed);
        self.saw_first_read = false;
        Ok(russh_sftp::protocol::Handle {
            id,
            handle: "file-1".into(),
        })
    }

    async fn read(
        &mut self,
        id: u32,
        _handle: String,
        offset: u64,
        len: u32,
    ) -> Result<russh_sftp::protocol::Data, Self::Error> {
        if !self.saw_first_read {
            self.saw_first_read = true;
            self.state
                .first_reads
                .lock()
                .unwrap()
                .push((self.open_seq, offset));
            if self.open_seq >= 1 {
                self.state
                    .first_read_offset_second_open
                    .store(offset, Ordering::Relaxed);
            }
        }
        self.state
            .max_read_offset
            .fetch_max(offset, Ordering::Relaxed);
        if self.open_seq == 0 && offset >= 64 * 1024 {
            let until = tokio::time::Instant::now() + Duration::from_secs(10);
            while self.state.hold_first_open.load(Ordering::Relaxed)
                && tokio::time::Instant::now() < until
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }
        if !self.state.chunk_delay.is_zero() {
            tokio::time::sleep(self.state.chunk_delay).await;
        }
        let start = offset as usize;
        if start >= self.state.body.len() {
            return Err(russh_sftp::protocol::StatusCode::Eof);
        }
        let end = (start + len as usize).min(self.state.body.len());
        Ok(russh_sftp::protocol::Data {
            id,
            data: self.state.body[start..end].to_vec(),
        })
    }

    async fn close(
        &mut self,
        id: u32,
        _handle: String,
    ) -> Result<russh_sftp::protocol::Status, Self::Error> {
        Ok(russh_sftp::protocol::Status {
            id,
            status_code: russh_sftp::protocol::StatusCode::Ok,
            error_message: "ok".into(),
            language_tag: "en-US".into(),
        })
    }
}

struct SshSessionHandler {
    state: Arc<SftpFixtureState>,
    channels: Arc<Mutex<HashMap<russh::ChannelId, russh::Channel<russh::server::Msg>>>>,
}

impl russh::server::Handler for SshSessionHandler {
    type Error = russh::Error;

    async fn auth_password(
        &mut self,
        user: &str,
        password: &str,
    ) -> Result<russh::server::Auth, Self::Error> {
        if user == self.state.expected_user && password == self.state.expected_pass {
            Ok(russh::server::Auth::Accept)
        } else {
            Ok(russh::server::Auth::reject())
        }
    }

    async fn channel_open_session(
        &mut self,
        channel: russh::Channel<russh::server::Msg>,
        reply: russh::server::ChannelOpenHandle,
        _session: &mut russh::server::Session,
    ) -> Result<(), Self::Error> {
        self.channels.lock().unwrap().insert(channel.id(), channel);
        let _ = reply.accept().await;
        Ok(())
    }

    async fn subsystem_request(
        &mut self,
        channel_id: russh::ChannelId,
        name: &str,
        session: &mut russh::server::Session,
    ) -> Result<(), Self::Error> {
        if name == "sftp"
            && let Some(channel) = self.channels.lock().unwrap().remove(&channel_id)
        {
            session.channel_success(channel_id)?;
            let handler = SftpSubHandler {
                state: Arc::clone(&self.state),
                open_seq: 0,
                saw_first_read: false,
            };
            tokio::spawn(async move {
                russh_sftp::server::run(channel.into_stream(), handler).await;
            });
        }
        Ok(())
    }
}

struct SftpTestServer {
    state: Arc<SftpFixtureState>,
}

impl russh::server::Server for SftpTestServer {
    type Handler = SshSessionHandler;

    fn new_client(&mut self, _peer_addr: Option<SocketAddr>) -> Self::Handler {
        SshSessionHandler {
            state: Arc::clone(&self.state),
            channels: Arc::new(Mutex::new(HashMap::new())),
        }
    }
}

struct SftpServerHandle {
    addr: SocketAddr,
    known_hosts_line: String,
    state: Arc<SftpFixtureState>,
    shutdown: Option<tokio::sync::oneshot::Sender<()>>,
    thread: Option<thread::JoinHandle<()>>,
}

impl Drop for SftpServerHandle {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(());
        }
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

fn random_ed25519_key() -> russh::keys::PrivateKey {
    let mut seed = [0u8; 32];
    getrandom::fill(&mut seed).unwrap();
    let kp = russh::keys::ssh_key::private::Ed25519Keypair::from_seed(&seed);
    russh::keys::PrivateKey::from(kp)
}

fn spawn_sftp_server(
    body: Vec<u8>,
    user: &str,
    pass: &str,
    chunk_delay: Duration,
) -> SftpServerHandle {
    let key = random_ed25519_key();
    let pub_openssh = key.public_key().to_openssh().unwrap();
    let state = Arc::new(SftpFixtureState {
        body,
        expected_user: user.to_owned(),
        expected_pass: pass.to_owned(),
        chunk_delay,
        max_read_offset: AtomicU64::new(0),
        first_read_offset_second_open: AtomicU64::new(0),
        open_count: AtomicUsize::new(0),
        first_reads: std::sync::Mutex::new(Vec::new()),
        hold_first_open: std::sync::atomic::AtomicBool::new(false),
    });

    let std_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = std_listener.local_addr().unwrap();
    std_listener.set_nonblocking(true).unwrap();
    let known_hosts_line = format!("[127.0.0.1]:{} {pub_openssh}\n", addr.port());

    let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
    let state_bg = Arc::clone(&state);

    let thread = thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async move {
            let config = Arc::new(russh::server::Config {
                keys: vec![key],
                inactivity_timeout: Some(Duration::from_secs(15)),
                ..Default::default()
            });
            let listener = tokio::net::TcpListener::from_std(std_listener).unwrap();
            let mut server = SftpTestServer { state: state_bg };
            tokio::select! {
                _ = russh::server::Server::run_on_socket(&mut server, config, &listener) => {}
                _ = shutdown_rx => {}
            }
        });
    });

    SftpServerHandle {
        addr,
        known_hosts_line,
        state,
        shutdown: Some(shutdown_tx),
        thread: Some(thread),
    }
}

// ---------------------------------------------------------------------------
// Integration tests through fetchpath-session
// ---------------------------------------------------------------------------

#[test]
fn ftp_authenticated_download_resume_and_secret_hygiene_through_session() {
    let dir = tempfile::tempdir().unwrap();
    let queue_path = dir.path().join("queue-v1.json");
    let destination = dir.path().join("ftp-artifact.bin");
    let secret_pass = "ftp-top-secret-password-99";
    let payload: Vec<u8> = (0usize..(256 * 1024))
        .map(|i| ((i.wrapping_mul(29) ^ (i >> 4)) & 0xff) as u8)
        .collect();
    let expected_sha = sha256_hex(&payload);

    // Server drops the first RETR after 128 KiB so fetchpath-core commits a
    // checkpoint and resumes via FTP REST on attempt 2.
    let server = spawn_ftp_server(FtpServerConfig {
        body: payload.clone(),
        expected_user: "alice".into(),
        expected_pass: secret_pass.into(),
        drop_first_after: Some(128 * 1024),
        chunk_delay: Duration::ZERO,
        tls_config: None,
    });
    let url = format!("ftp://{}/artifact.bin", server.addr);

    let session = fixture_session(queue_path.clone());
    let engine = Engine::new(Arc::clone(&session));
    let client = InProcessClient::manual(Arc::clone(&engine));

    // Wrong password fails closed with source.authentication_failed (never auto-retried).
    let bad_cred = session
        .register_compatibility_credential(
            &url,
            CompatibilityContext {
                authentication: Some(Authentication::Password {
                    username: "alice".into(),
                    password: CredentialSecret::new("wrong-pass"),
                }),
                timeout: Some(Duration::from_secs(10)),
                ..CompatibilityContext::default()
            },
        )
        .unwrap();
    let bad_job = job_of(
        client
            .execute(&CommandEnvelope::new(
                ClientId::random(),
                create_cred_job(bad_cred, &dir.path().join("wrong.bin"), None),
            ))
            .unwrap(),
    );
    let bad_final = wait_until_settled(&client, &bad_job.job_id, Duration::from_secs(15));
    assert_eq!(bad_final.state, JobState::Failed);
    assert_eq!(
        bad_final.error.as_ref().map(|e| e.code.as_str()),
        Some("source.authentication_failed")
    );
    assert!(!dir.path().join("wrong.bin").exists());

    // Valid credential ref downloads, checkpoints before drop, resumes via REST, and verifies SHA-256.
    let good_cred = session
        .register_compatibility_credential(
            &url,
            CompatibilityContext {
                authentication: Some(Authentication::Password {
                    username: "alice".into(),
                    password: CredentialSecret::new(secret_pass),
                }),
                timeout: Some(Duration::from_secs(10)),
                ..CompatibilityContext::default()
            },
        )
        .unwrap();
    let good_job = job_of(
        client
            .execute(&CommandEnvelope::new(
                ClientId::random(),
                create_cred_job(good_cred.clone(), &destination, Some(expected_sha.clone())),
            ))
            .unwrap(),
    );

    // Neither queue-v1.json nor DPAPI-sealed compat-secrets may ever contain the plaintext password.
    assert_secret_absent_from_dir(dir.path(), secret_pass);

    let done = wait_until_settled(&client, &good_job.job_id, Duration::from_secs(15));
    assert_eq!(done.state, JobState::Completed, "job: {done:?}");
    assert_eq!(done.observed_sha256.as_deref(), Some(expected_sha.as_str()));
    assert_eq!(std::fs::read(&destination).unwrap(), payload);
    assert!(
        server.observed_rest_offset.load(Ordering::Relaxed) > 0,
        "FTP resume must send REST with committed offset > 0"
    );
    assert!(server.retr_count.load(Ordering::Relaxed) >= 2);

    // Sealed credential file is cleaned up once the job completes.
    let sealed_file = dir
        .path()
        .join("compat-secrets")
        .join(format!("{}.bin", good_cred.as_str()));
    assert!(
        !sealed_file.exists(),
        "sealed compatibility secret should be deleted on completion"
    );
    assert_secret_absent_from_dir(dir.path(), secret_pass);
}

#[test]
fn ftps_strict_tls_verification_accepts_trusted_ca_and_rejects_untrusted() {
    let dir = tempfile::tempdir().unwrap();
    let queue_path = dir.path().join("queue-v1.json");
    let (tls_config, ca_pem) = build_ftps_tls_material();
    let payload: Vec<u8> = (0usize..(128 * 1024))
        .map(|i| ((i.wrapping_mul(13) + 7) & 0xff) as u8)
        .collect();
    let expected_sha = sha256_hex(&payload);

    let server = spawn_ftp_server(FtpServerConfig {
        body: payload.clone(),
        expected_user: "ftpsuser".into(),
        expected_pass: "ftps-secret-pw".into(),
        drop_first_after: None,
        chunk_delay: Duration::ZERO,
        tls_config: Some(tls_config),
    });
    let url = format!("ftps://{}/secure.bin", server.addr);

    let session = fixture_session(queue_path);
    let engine = Engine::new(Arc::clone(&session));
    let client = InProcessClient::manual(Arc::clone(&engine));

    // 1) Without trusting our ephemeral CA, FTPS MUST fail closed.
    let untrusted_cred = session
        .register_compatibility_credential(
            &url,
            CompatibilityContext {
                authentication: Some(Authentication::Password {
                    username: "ftpsuser".into(),
                    password: CredentialSecret::new("ftps-secret-pw"),
                }),
                tls_ca_pem: None,
                timeout: Some(Duration::from_secs(10)),
                ..CompatibilityContext::default()
            },
        )
        .unwrap();
    let untrusted_dest = dir.path().join("untrusted.bin");
    let untrusted_job = job_of(
        client
            .execute(&CommandEnvelope::new(
                ClientId::random(),
                create_cred_job(untrusted_cred, &untrusted_dest, None),
            ))
            .unwrap(),
    );
    let untrusted_final =
        wait_until_settled(&client, &untrusted_job.job_id, Duration::from_secs(15));
    assert_eq!(untrusted_final.state, JobState::Failed);
    assert_eq!(
        untrusted_final.error.as_ref().map(|e| e.code.as_str()),
        Some("source.certificate_untrusted"),
        "untrusted FTPS cert must fail closed with source.certificate_untrusted, got: {:?}",
        untrusted_final.error
    );
    assert!(!untrusted_dest.exists());

    // 2) With the trusted CA bundle supplied explicitly, FTPS completes and matches SHA-256.
    let trusted_cred = session
        .register_compatibility_credential(
            &url,
            CompatibilityContext {
                authentication: Some(Authentication::Password {
                    username: "ftpsuser".into(),
                    password: CredentialSecret::new("ftps-secret-pw"),
                }),
                tls_ca_pem: Some(ca_pem),
                timeout: Some(Duration::from_secs(10)),
                ..CompatibilityContext::default()
            },
        )
        .unwrap();
    let trusted_dest = dir.path().join("trusted.bin");
    let trusted_job = job_of(
        client
            .execute(&CommandEnvelope::new(
                ClientId::random(),
                create_cred_job(trusted_cred, &trusted_dest, Some(expected_sha.clone())),
            ))
            .unwrap(),
    );
    let trusted_final = wait_until_settled(&client, &trusted_job.job_id, Duration::from_secs(15));
    assert_eq!(
        trusted_final.state,
        JobState::Completed,
        "job: {trusted_final:?}"
    );
    assert_eq!(
        trusted_final.observed_sha256.as_deref(),
        Some(expected_sha.as_str())
    );
    assert_eq!(std::fs::read(&trusted_dest).unwrap(), payload);
    assert_secret_absent_from_dir(dir.path(), "ftps-secret-pw");
}

#[test]
fn sftp_known_hosts_auth_resume_and_cancel_through_session() {
    let dir = tempfile::tempdir().unwrap();
    let queue_path = dir.path().join("queue-v1.json");
    let secret_pass = "sftp-ultra-secret-77";
    let payload: Vec<u8> = (0usize..(256 * 1024))
        .map(|i| ((i.wrapping_mul(41) ^ (i >> 3)) & 0xff) as u8)
        .collect();
    let expected_sha = sha256_hex(&payload);

    let server = spawn_sftp_server(
        payload.clone(),
        "sftpuser",
        secret_pass,
        Duration::from_millis(25),
    );
    server.state.hold_first_open.store(true, Ordering::Relaxed);
    let url = format!("sftp://{}/remote/file.bin", server.addr);

    let good_known_hosts = dir.path().join("known_hosts_good");
    std::fs::write(&good_known_hosts, &server.known_hosts_line).unwrap();

    // Generate a mismatched host key for negative verification.
    let wrong_key = random_ed25519_key();
    let bad_known_hosts = dir.path().join("known_hosts_bad");
    std::fs::write(
        &bad_known_hosts,
        format!(
            "[127.0.0.1]:{} {}\n",
            server.addr.port(),
            wrong_key.public_key().to_openssh().unwrap()
        ),
    )
    .unwrap();

    let session = fixture_session(queue_path);
    let engine = Engine::new(Arc::clone(&session));
    let client = InProcessClient::manual(Arc::clone(&engine));

    // 1) Plain sftp:// without CredentialRef / known_hosts fails closed before queuing.
    let plain_err = client
        .execute(&CommandEnvelope::new(
            ClientId::random(),
            Command::CreateJob {
                request: JobRequest::File {
                    input: JobInput::Url {
                        url: SensitiveUrl::try_from(url.clone()).unwrap(),
                    },
                    destination: DestinationIntent {
                        path: dir.path().join("plain-sftp.bin").display().to_string(),
                        conflict: ConflictPolicy::Ask,
                    },
                    not_before: None,
                    expected_sha256: None,
                },
            },
        ))
        .unwrap_err();
    assert_eq!(plain_err.code.as_str(), "input.invalid_request");

    // 2) Mismatched known_hosts fails closed with source.host_key_rejected.
    let bad_kh_cred = session
        .register_compatibility_credential(
            &url,
            CompatibilityContext {
                authentication: Some(Authentication::Password {
                    username: "sftpuser".into(),
                    password: CredentialSecret::new(secret_pass),
                }),
                ssh_known_hosts: Some(bad_known_hosts),
                timeout: Some(Duration::from_secs(10)),
                ..CompatibilityContext::default()
            },
        )
        .unwrap();
    let bad_kh_dest = dir.path().join("bad-kh.bin");
    let bad_kh_job = job_of(
        client
            .execute(&CommandEnvelope::new(
                ClientId::random(),
                create_cred_job(bad_kh_cred, &bad_kh_dest, None),
            ))
            .unwrap(),
    );
    let bad_kh_final = wait_until_settled(&client, &bad_kh_job.job_id, Duration::from_secs(15));
    assert_eq!(bad_kh_final.state, JobState::Failed);
    assert_eq!(
        bad_kh_final.error.as_ref().map(|e| e.code.as_str()),
        Some("source.host_key_rejected")
    );
    assert!(!bad_kh_dest.exists());

    // 3) Valid known_hosts + password: pause mid-transfer -> resume from checkpoint -> complete.
    let resume_cred = session
        .register_compatibility_credential(
            &url,
            CompatibilityContext {
                authentication: Some(Authentication::Password {
                    username: "sftpuser".into(),
                    password: CredentialSecret::new(secret_pass),
                }),
                ssh_known_hosts: Some(good_known_hosts.clone()),
                timeout: Some(Duration::from_secs(15)),
                ..CompatibilityContext::default()
            },
        )
        .unwrap();
    let resume_dest = dir.path().join("sftp-resumed.bin");
    let resume_job = job_of(
        client
            .execute(&CommandEnvelope::new(
                ClientId::random(),
                create_cred_job(resume_cred, &resume_dest, Some(expected_sha.clone())),
            ))
            .unwrap(),
    );

    // Wait until at least one chunk has been received, then pause. A slow
    // runner can spend seconds on the SSH handshake, so the wait is generous
    // and a timeout fails here instead of pausing before any byte arrived.
    let wait_bytes = Instant::now() + Duration::from_secs(60);
    let mut reached = false;
    while Instant::now() < wait_bytes {
        let CommandResult::Job { job } = client
            .send(
                &ClientId::random(),
                Command::GetJob {
                    job_id: resume_job.job_id.clone(),
                },
            )
            .unwrap()
        else {
            unreachable!();
        };
        assert_ne!(
            job.state,
            JobState::Completed,
            "the paced transfer finished before it could be paused"
        );
        if job.progress.bytes_received >= 32 * 1024 {
            reached = true;
            break;
        }
        thread::sleep(Duration::from_millis(15));
    }
    assert!(reached, "no SFTP bytes arrived within 60 s");
    let paused = job_of(
        client
            .execute(&CommandEnvelope::new(
                ClientId::random(),
                Command::Pause {
                    job_id: resume_job.job_id.clone(),
                },
            ))
            .unwrap(),
    );
    assert_eq!(paused.state, JobState::Paused);
    assert!(
        paused.progress.bytes_received < payload.len() as u64,
        "pause must land mid-transfer to prove a seek (paused at {} bytes)",
        paused.progress.bytes_received
    );
    assert!(!resume_dest.exists());

    // Resume from committed checkpoint and finish.
    server.state.hold_first_open.store(false, Ordering::Relaxed);
    let resumed = job_of(
        client
            .execute(&CommandEnvelope::new(
                ClientId::random(),
                Command::Resume {
                    job_id: resume_job.job_id.clone(),
                },
            ))
            .unwrap(),
    );
    let resumed_done = wait_until_settled(&client, &resume_job.job_id, Duration::from_secs(15));
    assert_eq!(
        resumed_done.state,
        JobState::Completed,
        "job: {resumed_done:?}"
    );
    assert_eq!(
        resumed_done.observed_sha256.as_deref(),
        Some(expected_sha.as_str())
    );
    assert_eq!(std::fs::read(&resume_dest).unwrap(), payload);
    assert!(
        server
            .state
            .first_read_offset_second_open
            .load(Ordering::Relaxed)
            > 0,
        "resumed SFTP transfer must seek past byte 0 (saw offset {}; paused at {} bytes,          {} bytes right after resume; first reads per open {:?})",
        server
            .state
            .first_read_offset_second_open
            .load(Ordering::Relaxed),
        paused.progress.bytes_received,
        resumed.progress.bytes_received,
        server.state.first_reads.lock().unwrap()
    );

    // 4) Cancel an active SFTP transfer cleanly (staging removed, nothing published).
    let cancel_cred = session
        .register_compatibility_credential(
            &url,
            CompatibilityContext {
                authentication: Some(Authentication::Password {
                    username: "sftpuser".into(),
                    password: CredentialSecret::new(secret_pass),
                }),
                ssh_known_hosts: Some(good_known_hosts),
                timeout: Some(Duration::from_secs(15)),
                ..CompatibilityContext::default()
            },
        )
        .unwrap();
    let cancel_dest = dir.path().join("sftp-cancelled.bin");
    let cancel_job = job_of(
        client
            .execute(&CommandEnvelope::new(
                ClientId::random(),
                create_cred_job(cancel_cred, &cancel_dest, None),
            ))
            .unwrap(),
    );
    let wait_cancel = Instant::now() + Duration::from_secs(10);
    while Instant::now() < wait_cancel {
        let CommandResult::Job { job } = client
            .send(
                &ClientId::random(),
                Command::GetJob {
                    job_id: cancel_job.job_id.clone(),
                },
            )
            .unwrap()
        else {
            unreachable!();
        };
        if job.progress.bytes_received > 0 {
            break;
        }
        thread::sleep(Duration::from_millis(15));
    }
    client
        .execute(&CommandEnvelope::new(
            ClientId::random(),
            Command::Cancel {
                job_id: cancel_job.job_id.clone(),
                retain_partial: false,
            },
        ))
        .unwrap();
    let cancelled_final = wait_until_settled(&client, &cancel_job.job_id, Duration::from_secs(10));
    assert_eq!(cancelled_final.state, JobState::Cancelled);
    assert!(!cancel_dest.exists());
    assert_secret_absent_from_dir(dir.path(), secret_pass);
}

#[test]
fn agent_and_device_cannot_use_compatibility_credential_ref() {
    let dir = tempfile::tempdir().unwrap();
    let queue_path = dir.path().join("queue-v1.json");
    let session = fixture_session(queue_path);
    let cred = session
        .register_compatibility_credential(
            "ftp://127.0.0.1:21/file.bin",
            CompatibilityContext {
                authentication: Some(Authentication::Password {
                    username: "user".into(),
                    password: CredentialSecret::new("secret"),
                }),
                ..CompatibilityContext::default()
            },
        )
        .unwrap();

    let engine = Engine::new(Arc::clone(&session));
    let agent = InProcessClient::manual(Arc::clone(&engine))
        .with_principal(Principal::Agent(AgentName::try_from("helper").unwrap()));
    let device = InProcessClient::manual(Arc::clone(&engine)).with_principal(Principal::Device(
        DeviceId::try_from("dev01".to_owned()).unwrap(),
    ));

    let cmd = create_cred_job(cred, &dir.path().join("denied.bin"), None);
    for client in [&agent, &device] {
        let err = client
            .execute(&CommandEnvelope::new(ClientId::random(), cmd.clone()))
            .unwrap_err();
        assert_eq!(err.code.as_str(), "policy.credentials_not_allowed");
    }

    let user = InProcessClient::manual(Arc::clone(&engine));
    let CommandResult::Jobs { jobs } = user
        .send(
            &ClientId::random(),
            Command::ListJobs {
                filter: JobFilter::All,
            },
        )
        .unwrap()
    else {
        unreachable!();
    };
    assert!(jobs.is_empty());

    // L2 regression: a single CredentialRef cannot be bound to two live jobs.
    let future = fetchpath_protocol::Timestamp::from_unix_ms(
        fetchpath_protocol::Timestamp::now().unix_ms() + 3_600_000,
    );
    let cred2 = session
        .register_compatibility_credential(
            "ftp://127.0.0.1:21/file.bin",
            CompatibilityContext {
                authentication: Some(Authentication::Password {
                    username: "user".into(),
                    password: CredentialSecret::new("secret"),
                }),
                ..CompatibilityContext::default()
            },
        )
        .unwrap();
    let sched_cmd = |dest: PathBuf| Command::CreateJob {
        request: JobRequest::File {
            input: JobInput::CredentialRef {
                credential_ref: cred2.clone(),
            },
            destination: DestinationIntent {
                path: dest.display().to_string(),
                conflict: ConflictPolicy::Ask,
            },
            not_before: Some(future),
            expected_sha256: None,
        },
    };
    user.execute(&CommandEnvelope::new(
        ClientId::random(),
        sched_cmd(dir.path().join("first.bin")),
    ))
    .unwrap();
    let dup = user
        .execute(&CommandEnvelope::new(
            ClientId::random(),
            sched_cmd(dir.path().join("second.bin")),
        ))
        .unwrap_err();
    assert_eq!(dup.code.as_str(), "input.invalid_request");
}

#[test]
fn compatibility_commands_are_local_user_only() {
    let dir = tempfile::tempdir().unwrap();
    let engine = Engine::new(fixture_session(dir.path().join("queue-v1.json")));
    for principal in ["browser", "agent:helper", "device:localweb"] {
        let principal = Principal::try_from(principal).unwrap();
        for command in [
            Command::RegisterCompatibilityCredential {
                sealed: SealedCompatibilityCredential::new("invalid".into()),
            },
            Command::ForgetCompatibilityCredential {
                credential_ref: CredentialRef::random(),
            },
        ] {
            let error = engine
                .execute_as(
                    &principal,
                    &CommandEnvelope::new(ClientId::random(), command),
                )
                .unwrap_err();
            assert_eq!(error.code.as_str(), "policy.credentials_not_allowed");
        }
    }
}

#[cfg(windows)]
#[test]
fn sealed_ipc_registration_and_forget_leave_no_secrets_in_queue_storage() {
    use fetchpath_session::browser_inbox::{
        CompatibilityAuthentication, seal_compatibility_credential,
    };
    const PASSWORD: &str = "fixture-ipc-password-195AE8D2";
    const URL: &str = "ftp://example.test/file.bin";
    let dir = tempfile::tempdir().unwrap();
    let queue_path = dir.path().join("queue-v1.json");
    let session = fixture_session(queue_path.clone());
    let engine = Engine::new(Arc::clone(&session));
    let client = InProcessClient::manual(Arc::clone(&engine));
    let client_id = ClientId::random();
    let seal = |url| {
        seal_compatibility_credential(
            url,
            Some(CompatibilityAuthentication::Password {
                username: "fixture-user",
                password: PASSWORD,
            }),
            None,
            None,
        )
        .unwrap()
    };
    let sealed = seal(URL);
    assert!(!sealed.contains(PASSWORD));
    let command = |sealed: String| Command::RegisterCompatibilityCredential {
        sealed: SealedCompatibilityCredential::new(sealed),
    };
    let bad = client.send(&client_id, command(seal("ftp://@example.test/file.bin")));
    assert_eq!(bad.unwrap_err().code.as_str(), "compat.invalid_credential");
    let registration = CommandEnvelope::new(client_id.clone(), command(sealed.clone()));
    let register = || {
        let CommandResult::CompatibilityCredentialRegistered { credential_ref } =
            client.execute(&registration).unwrap()
        else {
            panic!("expected credential reference");
        };
        credential_ref
    };
    let file = |id: &CredentialRef| dir.path().join("compat-secrets").join(format!("{id}.bin"));
    let bound = register();
    let forgotten = register();
    let unbound = register();
    assert_ne!(bound, forgotten);
    for id in [&bound, &forgotten, &unbound] {
        assert!(file(id).is_file());
    }
    for _ in 0..2 {
        assert_eq!(
            client
                .send(
                    &client_id,
                    Command::ForgetCompatibilityCredential {
                        credential_ref: forgotten.clone(),
                    },
                )
                .unwrap(),
            CommandResult::CompatibilityCredentialForgotten
        );
    }
    assert!(!file(&forgotten).exists());

    let mut create = create_cred_job(bound.clone(), &dir.path().join("file.bin"), None);
    let Command::CreateJob {
        request: JobRequest::File { not_before, .. },
    } = &mut create
    else {
        unreachable!();
    };
    *not_before = Some(fetchpath_protocol::Timestamp::from_unix_ms(
        fetchpath_protocol::Timestamp::now().unix_ms() + 3_600_000,
    ));
    let job = job_of(client.send(&client_id, create).unwrap());
    assert_eq!(job.state, JobState::Queued);
    assert!(job.not_before.is_some());
    let refusal = client.send(
        &client_id,
        Command::ForgetCompatibilityCredential {
            credential_ref: bound.clone(),
        },
    );
    assert_eq!(refusal.unwrap_err().code.as_str(), "compat.forget_refused");

    let read = |name| std::fs::read(dir.path().join(name)).unwrap();
    let database = read("queue-v1.sqlite3");
    let wal = read("queue-v1.sqlite3-wal");
    let command_id = registration.command_id.to_string();
    for bytes in [&database, &wal] {
        for forbidden in [PASSWORD, &sealed, command_id.as_str(), unbound.as_str()] {
            assert!(
                !bytes
                    .windows(forbidden.len())
                    .any(|span| span == forbidden.as_bytes()),
                "credential registration reached queue storage"
            );
        }
    }
    // The bound ref is outside the cap. The existing unbound ref occupies
    // one slot, and forgetting a different one makes room for another retry.
    let extra: Vec<_> = (0..31).map(|_| register()).collect();
    let limit = client.execute(&registration).unwrap_err();
    assert_eq!(limit.code.as_str(), "compat.invalid_credential");
    assert!(
        limit
            .message
            .contains("32 unused compatibility credentials")
    );
    client
        .send(
            &client_id,
            Command::ForgetCompatibilityCredential {
                credential_ref: extra[0].clone(),
            },
        )
        .unwrap();
    assert_ne!(register(), extra[0]);
    drop(client);
    drop(engine);
    drop(session);
    let _restarted = fixture_session(queue_path);
    assert!(!file(&unbound).exists());
    assert!(file(&bound).is_file());
}
