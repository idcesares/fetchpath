//! The engine transport on Unix: a stream socket in a private directory.
//!
//! Mirrors the Windows `ffi` module's surface so the framing, handshake and
//! limits above it stay shared. Protection comes from three layers: the
//! socket lives in a directory only its owner may enter (mode 0700, checked,
//! never a symlink), the socket file itself is 0600, and every accepted
//! connection's peer uid (`SO_PEERCRED`) must equal the engine's effective
//! uid. Root passes the directory check, so the peer check is what stops it.

use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Longest socket path the kernel accepts (`sun_path`, including its NUL).
const MAX_SOCKET_PATH: usize = 107;

pub type NativeName = PathBuf;

pub fn native(text: &str) -> NativeName {
    PathBuf::from(text)
}

/// One connected end. Read and written through `&UnixStream`, so a reading
/// and a writing thread can share it; their timeouts are separate options.
pub struct Handle(UnixStream);

pub enum Wait {
    Done(u32),
    TimedOut,
}

fn would_time_out(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
    )
}

/// Reads up to `buffer.len()` bytes. `Ok(Wait::Done(0))` means the peer
/// closed the connection.
pub fn read(handle: &Handle, buffer: &mut [u8], timeout: Option<Duration>) -> io::Result<Wait> {
    if timeout.is_some_and(|left| left.is_zero()) {
        return Ok(Wait::TimedOut);
    }
    handle.0.set_read_timeout(timeout)?;
    loop {
        match (&handle.0).read(buffer) {
            Ok(read) => return Ok(Wait::Done(u32::try_from(read).unwrap_or(u32::MAX))),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) if would_time_out(&error) => return Ok(Wait::TimedOut),
            Err(error) => return Err(error),
        }
    }
}

/// Writes all of `buffer` by the deadline, recomputing what is left before
/// every write so a large frame cannot outlast it.
pub fn write_all(handle: &Handle, mut buffer: &[u8], timeout: Option<Duration>) -> io::Result<()> {
    let deadline = timeout.map(|value| Instant::now() + value);
    while !buffer.is_empty() {
        let left = deadline.map(|at| at.saturating_duration_since(Instant::now()));
        if left.is_some_and(|left| left.is_zero()) {
            return Err(io::ErrorKind::TimedOut.into());
        }
        handle.0.set_write_timeout(left)?;
        match (&handle.0).write(buffer) {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(written) => buffer = &buffer[written..],
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) if would_time_out(&error) => return Err(io::ErrorKind::TimedOut.into()),
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

pub enum OpenError {
    /// No engine is listening.
    NotFound,
    /// Kept for parity with the Windows transport; a Unix socket queues
    /// connections instead.
    #[allow(dead_code)]
    Busy,
    Other(io::Error),
}

pub fn open_client(path: &Path, _timeout: Duration) -> Result<Handle, OpenError> {
    match UnixStream::connect(path) {
        Ok(stream) => Ok(Handle(stream)),
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
            ) =>
        {
            Err(OpenError::NotFound)
        }
        Err(error) => Err(OpenError::Other(error)),
    }
}

pub fn disconnect(handle: &Handle) {
    let _ = handle.0.shutdown(std::net::Shutdown::Both);
}

pub fn effective_uid() -> u32 {
    // SAFETY: geteuid has no preconditions and cannot fail.
    unsafe { libc::geteuid() }
}

/// The current user, as the decimal uid.
pub fn current_user_sid() -> io::Result<String> {
    Ok(effective_uid().to_string())
}

/// The uid of the process on the other end, from the kernel (`SO_PEERCRED`),
/// as it was when that process connected.
pub fn peer_uid(handle: &Handle) -> io::Result<u32> {
    let mut credentials = libc::ucred {
        pid: 0,
        uid: u32::MAX,
        gid: u32::MAX,
    };
    let mut length = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: the fd is the open socket `handle` owns; the out pointer and
    // its length describe a live, correctly sized `ucred`.
    let status = unsafe {
        libc::getsockopt(
            handle.0.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&raw mut credentials).cast(),
            &mut length,
        )
    };
    if status != 0 {
        return Err(io::Error::last_os_error());
    }
    if length as usize != std::mem::size_of::<libc::ucred>() {
        return Err(io::Error::other("short peer credentials"));
    }
    Ok(credentials.uid)
}

/// A file's owner and mode, for diagnostics and tests.
pub fn path_security_sddl(path: &Path) -> io::Result<String> {
    let metadata = std::fs::symlink_metadata(path)?;
    Ok(format!(
        "uid={} mode={:o}",
        metadata.uid(),
        metadata.mode() & 0o7777
    ))
}

fn private_error(path: &Path, why: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        format!("{} {why}", path.display()),
    )
}

/// Refuses anything but a regular file or directory (as `dir`) that this
/// user owns and nobody else can read, write or enter.
pub fn check_private(path: &Path, dir: bool) -> io::Result<()> {
    let metadata = std::fs::symlink_metadata(path)?;
    let kind_ok = if dir {
        metadata.file_type().is_dir()
    } else {
        metadata.file_type().is_file()
    };
    if !kind_ok {
        return Err(private_error(
            path,
            "is not a plain file or folder (a link is refused)",
        ));
    }
    if metadata.uid() != effective_uid() {
        return Err(private_error(path, "belongs to another user"));
    }
    if metadata.mode() & 0o077 != 0 {
        return Err(private_error(
            path,
            "can be read or changed by other users; allow only its owner",
        ));
    }
    Ok(())
}

/// Creates `path` (and missing parents) as 0700, or checks an existing one
/// is private. An existing folder is never loosened or tightened here.
pub fn ensure_private_dir(path: &Path) -> io::Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
        && !parent.exists()
    {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(parent)?;
    }
    match std::fs::DirBuilder::new().mode(0o700).create(path) {
        Ok(()) => {
            // The umask may have taken bits away, never added: set exactly.
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))?;
        }
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error),
    }
    check_private(path, true)
}

/// Creates a file that must not exist yet, readable and writable only by
/// this user.
pub fn create_private_file(path: &Path) -> io::Result<std::fs::File> {
    std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
}

/// Binds the engine's socket at `path`, inside a private folder.
pub fn bind_listener(path: &Path) -> io::Result<UnixListener> {
    if path.as_os_str().len() > MAX_SOCKET_PATH {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "the engine socket path {} is longer than the {MAX_SOCKET_PATH} bytes a socket allows; \
                 use a shorter data folder",
                path.display()
            ),
        ));
    }
    if let Some(parent) = path.parent() {
        ensure_private_dir(parent)?;
    }
    let listener = UnixListener::bind(path)?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    listener.set_nonblocking(true)?;
    Ok(listener)
}

/// Waits for the next connection up to `timeout` (`None` waits for ever).
/// `Ok(None)` on timeout.
pub fn accept(listener: &UnixListener, timeout: Option<Duration>) -> io::Result<Option<Handle>> {
    let deadline = timeout.map(|value| Instant::now() + value);
    loop {
        match listener.accept() {
            Ok((stream, _)) => {
                stream.set_nonblocking(false)?;
                return Ok(Some(Handle(stream)));
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        }
        let left = deadline.map(|at| at.saturating_duration_since(Instant::now()));
        if left.is_some_and(|left| left.is_zero()) {
            return Ok(None);
        }
        let millis = left.map_or(-1, |left| {
            i32::try_from(left.as_millis().max(1)).unwrap_or(i32::MAX)
        });
        let mut poll = libc::pollfd {
            fd: listener.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: one live pollfd for the listener's open fd.
        let ready = unsafe { libc::poll(&mut poll, 1, millis) };
        if ready < 0 {
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::Interrupted {
                return Err(error);
            }
        }
    }
}

/// Removes leftover engine sockets in `dir`. Call only while holding the
/// single-owner lock, so no live engine's socket is taken away.
pub fn remove_stale_sockets(dir: &Path, prefix: &str) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if name.starts_with(prefix)
            && name.ends_with(".sock")
            && entry.file_type().is_ok_and(|kind| {
                use std::os::unix::fs::FileTypeExt;
                kind.is_socket()
            })
        {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}
