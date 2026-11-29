//! The desktop's connection to the engine (FP-055). The desktop owns no
//! queue: every command goes to `fetchpath engine`, and the window learns
//! about changes from the engine's queue event stream.
//!
//! The window starts the engine when it opens, and again after the engine
//! dies. It does not start one that was stopped on purpose (`fetchpath
//! engine stop`, an installer): a stopping engine removes its endpoint file,
//! a dead one leaves it behind. Then, or after three failed starts in a row,
//! the window waits for the person to start it.
//!
//! When the connection is lost, a ledgered command is resent to the next engine with
//! the same command id; the engine's ledger makes that safe: a change it
//! already committed is not made twice.

use fetchpath_protocol::client::Subscription;
use fetchpath_protocol::command::{Command, CommandEnvelope};
use fetchpath_protocol::error::{ErrorCode, ErrorScope};
use fetchpath_protocol::launch::{self, EngineHome, LAUNCH_WAIT};
use fetchpath_protocol::message::CommandResult;
use fetchpath_protocol::pipe::{Limits, PipeEngineClient};
use fetchpath_protocol::{ClientId, EngineClient, InstanceId, ProtocolError};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const QUEUE_CORRUPT: &str = "storage.queue_corrupt";

/// Where the engine program is: `fetchpath.exe`, which the installer puts
/// beside the desktop app. Whether it is there is checked at each launch, so
/// a file restored while the window is open is found.
pub fn engine_exe() -> Option<PathBuf> {
    Some(
        std::env::current_exe()
            .ok()?
            .parent()?
            .join("fetchpath.exe"),
    )
}

pub struct EngineLink {
    home: EngineHome,
    exe: Option<PathBuf>,
    client_id: ClientId,
    client: Mutex<Option<Arc<PipeEngineClient>>>,
    /// The selected instance survives connection loss and watcher restarts.
    instance: Mutex<Option<InstanceId>>,
    /// One start at a time; held while starting, never while sending.
    starting: Mutex<()>,
    /// Whether this window may start the engine by itself.
    may_start: AtomicBool,
    read_only: Mutex<Option<String>>,
    on_read_only_changed: Box<dyn Fn() + Send + Sync>,
}

/// The connection is gone or the engine is going, so another engine may
/// answer the same command. A timeout is not: the engine may still be at
/// work on it (a long media inspection), and sending it again would repeat
/// that work.
fn lost(error: &ProtocolError) -> bool {
    matches!(
        error.code.as_str(),
        "contract.engine_unavailable"
            | "contract.connection_lost"
            | "auth.handshake_failed"
            | "auth.engine_secret_missing"
    )
}

impl EngineLink {
    pub fn new(
        home: EngineHome,
        exe: Option<PathBuf>,
        on_read_only_changed: impl Fn() + Send + Sync + 'static,
    ) -> Self {
        Self {
            home,
            exe,
            client_id: ClientId::random(),
            client: Mutex::new(None),
            instance: Mutex::new(None),
            starting: Mutex::new(()),
            may_start: AtomicBool::new(true),
            read_only: Mutex::new(None),
            on_read_only_changed: Box::new(on_read_only_changed),
        }
    }

    pub fn read_only(&self) -> Option<String> {
        self.read_only
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn observe_error(&self, error: &ProtocolError) {
        if error.code.as_str() == QUEUE_CORRUPT {
            self.set_read_only(Some(error));
        }
    }

    fn set_read_only(&self, reason: Option<&ProtocolError>) {
        let next = reason.map(|error| {
            if error.code.as_str() == QUEUE_CORRUPT {
                "The download queue is damaged and read-only. Stop the engine before copying queue-v1.sqlite3 and queue-v1.sqlite3-wal (if present) together. To recover, restore a known-good backup before restarting.".into()
            } else {
                error.message.clone()
            }
        });
        let mut current = self.read_only.lock().unwrap_or_else(|e| e.into_inner());
        if *current != next {
            *current = next;
            drop(current);
            (self.on_read_only_changed)();
        }
    }

    fn observe(&self, result: &Result<CommandResult, ProtocolError>) {
        match result {
            Ok(CommandResult::EngineStatus { status }) => {
                self.set_read_only(status.queue_read_only.as_ref());
            }
            Err(error) => self.observe_error(error),
            _ => {}
        }
    }

    fn held(&self) -> std::sync::MutexGuard<'_, Option<Arc<PipeEngineClient>>> {
        self.client
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn missing_engine() -> ProtocolError {
        ProtocolError::new(
            ErrorCode::ENGINE_UNAVAILABLE,
            ErrorScope::Engine,
            "Fetchpath's engine (fetchpath.exe) is missing. Reinstall Fetchpath to restore it.",
        )
    }

    /// Lets the window start the engine again, after the person asked.
    pub fn allow_start(&self) {
        self.may_start.store(true, Ordering::SeqCst);
    }

    /// The person asked to stop the engine: no new one is started behind
    /// their back, and the shutdown is sent once, never resent to a successor.
    /// A connection that drops as the engine exits is the expected outcome.
    pub fn stop(&self) -> Result<(), ProtocolError> {
        self.may_start.store(false, Ordering::SeqCst);
        let envelope = CommandEnvelope::new(self.client_id.clone(), Command::EngineShutdown);
        let result = self.client().and_then(|client| client.execute(&envelope));
        self.forget();
        match result {
            Ok(_) => Ok(()),
            Err(error) if lost(&error) => Ok(()),
            Err(error) => Err(error),
        }
    }

    fn may_start(&self) -> bool {
        self.may_start.load(Ordering::SeqCst)
    }

    /// The engine was stopped on purpose: it removed its endpoint file.
    fn stopped_on_purpose(&self) -> bool {
        !self.home.endpoint_path().exists()
    }

    /// The current connection, or a new one to a running engine, which is
    /// started first only while the window may start it.
    fn client(&self) -> Result<Arc<PipeEngineClient>, ProtocolError> {
        if let Some(client) = self.held().as_ref() {
            return Ok(Arc::clone(client));
        }
        let _starting = self
            .starting
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        // Another caller may have connected while this one waited.
        if let Some(client) = self.held().as_ref() {
            return Ok(Arc::clone(client));
        }
        let client = if self.may_start() {
            let exe = self
                .exe
                .as_ref()
                .filter(|exe| exe.is_file())
                .ok_or_else(Self::missing_engine)?;
            launch::attach_or_launch(&self.home, exe, Limits::default(), LAUNCH_WAIT)?
        } else {
            launch::attach(&self.home, Limits::default())?
        };
        let mut instance = self
            .instance
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if instance.is_none() {
            *instance = client.instance_id();
        }
        let client = Arc::new(client.for_instance(instance.clone()));
        *self.held() = Some(Arc::clone(&client));
        Ok(client)
    }

    /// Forgets the connection so the next call finds the engine again.
    fn reset(&self, stale: &Arc<PipeEngineClient>) {
        let mut held = self.held();
        if held
            .as_ref()
            .is_some_and(|client| Arc::ptr_eq(client, stale))
        {
            *held = None;
        }
    }

    /// Sends one command; if the engine went away, finds the next one and
    /// sends the same envelope again.
    pub fn send(&self, command: Command) -> Result<CommandResult, ProtocolError> {
        let registration = matches!(command, Command::RegisterCompatibilityCredential { .. });
        let envelope = CommandEnvelope::new(self.client_id.clone(), command);
        if registration {
            let result = self.register_credential(&envelope).map_err(|mut error| {
                if error.scope == ErrorScope::Connection {
                    error
                        .message
                        .push_str(" Enter your sign-in details again and try again.");
                }
                error
            });
            self.observe(&result);
            return result;
        }
        let client = self.client()?;
        let result = match client.execute(&envelope) {
            Err(error) if lost(&error) => {
                self.reset(&client);
                self.client()?.execute(&envelope)
            }
            other => other,
        };
        self.observe(&result);
        result
    }

    fn register_credential(
        &self,
        envelope: &CommandEnvelope,
    ) -> Result<CommandResult, ProtocolError> {
        // The shared pipe client can replay connection_lost internally.
        // Registration bypasses the ledger, so use a fresh pipe for each
        // attempt and replay only when opening or authenticating it failed.
        const REPLY_TIMEOUT: Duration = Duration::from_secs(60);
        let client = self.client()?;
        let result = client.execute_dedicated(envelope, REPLY_TIMEOUT);
        match result {
            Err(error)
                if error.scope == ErrorScope::Connection
                    && matches!(
                        error.code.as_str(),
                        "contract.engine_unavailable" | "auth.handshake_failed"
                    ) =>
            {
                self.reset(&client);
                let fresh = self.client()?;
                let result = fresh.execute_dedicated(envelope, REPLY_TIMEOUT);
                if result.as_ref().is_err_and(lost) {
                    self.reset(&fresh);
                }
                result
            }
            Err(error) if lost(&error) => {
                self.reset(&client);
                Err(error)
            }
            other => other,
        }
    }

    /// Sends one long-running command on a dedicated pipe connection with an
    /// explicit timeout so it neither times out early nor blocks queue updates.
    pub fn send_dedicated(
        &self,
        command: Command,
        timeout: Duration,
    ) -> Result<CommandResult, ProtocolError> {
        let envelope = CommandEnvelope::new(self.client_id.clone(), command);
        let client = self.client()?;
        let result = match client.execute_dedicated(&envelope, timeout) {
            Err(error) if lost(&error) => {
                self.reset(&client);
                self.client()?.execute_dedicated(&envelope, timeout)
            }
            other => other,
        };
        result.inspect_err(|error| self.observe_error(error))
    }

    fn subscribe(&self, command: Command) -> Result<Subscription, ProtocolError> {
        let envelope = CommandEnvelope::new(self.client_id.clone(), command);
        let client = self.client()?;
        client.subscribe(&envelope).inspect_err(|error| {
            self.observe_error(error);
            if lost(error) {
                self.reset(&client);
            }
        })
    }

    fn forget(&self) {
        *self.held() = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::atomic::AtomicUsize;

    #[test]
    fn corruption_from_status_or_command_stays_read_only_until_healthy_status() {
        let notifications = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&notifications);
        let link = EngineLink::new(EngineHome::at(PathBuf::new()), None, move || {
            counted.fetch_add(1, Ordering::Relaxed);
        });
        let error = ProtocolError::new(
            ErrorCode::try_from(QUEUE_CORRUPT.to_owned()).unwrap(),
            ErrorScope::Engine,
            "The SQLite download list is damaged.",
        );
        let status = |reason| {
            Ok(CommandResult::EngineStatus {
                status: serde_json::from_value(json!({
                    "engine_version": "0.5.0", "schema_version": 1,
                    "started_at": "2026-11-27T10:00:00Z",
                    "connected_clients": 1, "active_jobs": 0, "queue_cursor": 0,
                    "queue_read_only": reason
                }))
                .unwrap(),
            })
        };
        link.observe(&status(Some(error.clone())));
        let message = link.read_only().unwrap();
        assert!(message.contains("queue-v1.sqlite3-wal"));
        assert!(message.contains("known-good backup"));
        link.observe(&Ok(CommandResult::Jobs { jobs: vec![] }));
        assert_eq!(link.read_only().as_deref(), Some(message.as_str()));
        link.observe(&status(None));
        assert!(link.read_only().is_none());
        link.observe(&Err(error));
        assert_eq!(link.read_only(), Some(message));
        assert_eq!(notifications.load(Ordering::Relaxed), 3);
    }
}

/// What the window is told.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Signal {
    /// Something in the queue changed.
    Queue,
    /// The engine is reachable (again).
    Connected,
    /// The engine cannot be reached. With `stopped`, the window will not
    /// start it by itself: it waits for the person, or for another client
    /// to start it. Otherwise it keeps trying.
    Disconnected { message: String, stopped: bool },
    /// Why the offers inbox started empty (its file was damaged), or none.
    /// Told on every connection and whenever it changes.
    InboxNotice(Option<String>),
}

/// How often at most the window is told the queue changed.
const COALESCE: Duration = Duration::from_millis(150);

/// Failed starts in a row before the window stops trying on its own.
const MAX_FAILED_STARTS: u32 = 3;

/// Stops a watcher: it lets go of the engine within about a second.
pub struct Watcher(Arc<AtomicBool>);

impl Watcher {
    pub fn stop(&self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

/// Follows the queue until stopped: tells the window when anything changes,
/// and when the engine is lost or back. While it follows, the engine counts
/// a client and stays running.
pub fn watch(link: Arc<EngineLink>, notify: impl Fn(Signal) + Send + 'static) -> Watcher {
    let stop = Arc::new(AtomicBool::new(false));
    let stopped = Arc::clone(&stop);
    std::thread::spawn(move || {
        // What the window was last told, so a state is reported once.
        let mut told: Option<(bool, bool)> = None;
        let mut inbox_told: Option<Option<String>> = None;
        let mut failed_starts = 0;
        let mut tell = |connected: bool, stopped: bool, message: String| {
            if told != Some((connected, stopped)) {
                told = Some((connected, stopped));
                notify(if connected {
                    Signal::Connected
                } else {
                    Signal::Disconnected { message, stopped }
                });
            }
        };
        while !stopped.load(Ordering::SeqCst) {
            let mut inbox_notice = None;
            let opened = link
                .send(Command::EngineStatus)
                .and_then(|result| match result {
                    CommandResult::EngineStatus { status } => {
                        inbox_notice = status.inbox_notice;
                        Ok(status.queue_cursor)
                    }
                    _ => Err(ProtocolError::malformed(
                        "unexpected answer to EngineStatus",
                    )),
                })
                .and_then(|cursor| {
                    link.subscribe(Command::SubscribeQueue {
                        after_cursor: cursor,
                    })
                });
            let mut events = match opened {
                Ok(subscription) => subscription.events,
                Err(error) => {
                    link.forget();
                    inbox_told = None;
                    if link.may_start() {
                        failed_starts += 1;
                        if failed_starts >= MAX_FAILED_STARTS {
                            link.may_start.store(false, Ordering::SeqCst);
                        }
                    }
                    tell(false, !link.may_start(), error.message);
                    std::thread::sleep(Duration::from_secs(1));
                    continue;
                }
            };
            failed_starts = 0;
            // Connected again, however it started: if this engine dies, the
            // window starts the next one.
            link.allow_start();
            tell(true, false, String::new());
            // A restarted engine may have a different notice, or none.
            if inbox_told.as_ref() != Some(&inbox_notice) {
                inbox_told = Some(inbox_notice.clone());
                notify(Signal::InboxNotice(inbox_notice));
            }
            // Whatever happened while it was away is on screen at once.
            notify(Signal::Queue);
            let mut pending = false;
            let mut last = Instant::now();
            while !stopped.load(Ordering::SeqCst) {
                let wait = if pending {
                    COALESCE.saturating_sub(last.elapsed())
                } else {
                    Duration::from_secs(1)
                };
                match events.next_item(wait) {
                    Ok(Some(_)) => pending = true,
                    Ok(None) => {}
                    Err(error) => {
                        link.observe_error(&error);
                        link.forget();
                        // A stopping engine removes its endpoint as it decides
                        // to stop, a moment before its connections close.
                        std::thread::sleep(Duration::from_millis(500));
                        if link.stopped_on_purpose() {
                            link.may_start.store(false, Ordering::SeqCst);
                        }
                        // The window forgets its notice on a disconnect, so the
                        // next connection tells it again, even if unchanged.
                        inbox_told = None;
                        tell(false, !link.may_start(), error.message);
                        break;
                    }
                }
                if pending && last.elapsed() >= COALESCE {
                    notify(Signal::Queue);
                    pending = false;
                    last = Instant::now();
                }
            }
        }
    });
    Watcher(stop)
}
