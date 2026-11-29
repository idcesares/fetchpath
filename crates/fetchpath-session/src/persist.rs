//! Transactional WAL queue storage and one-way legacy JSON migration.

use crate::durable::{DurableEngine, RecordDurable, ledger_cutoff};
use crate::types::{Approval, JobSnapshot, MultiSourceSpec, TorrentPolicy, is_false};
use crate::{ENGINE_SCHEMA_VERSION, QUEUE_SCHEMA_VERSION, QueueState};
use fetchpath_protocol::model::JobPriority;
use fetchpath_protocol::principal::Principal;
use rusqlite::{Connection, ErrorCode, OpenFlags};
use serde::{Deserialize, Serialize};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::Path;
use std::time::Duration;
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PersistedQueue {
    pub(crate) schema_version: u32,
    pub(crate) records: Vec<PersistedRecord>,
    /// The engine file generation and event cursor this queue committed
    /// (FP-051). Absent from a 0.1.0 file, which therefore reads and writes
    /// back unchanged.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub(crate) engine_generation: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub(crate) engine_cursor: u64,
}

pub(crate) fn is_zero(value: &u64) -> bool {
    *value == 0
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PersistedRecord {
    pub(crate) id: String,
    pub(crate) restart_url: Option<String>,
    #[serde(default)]
    pub(crate) credential_ref: Option<String>,
    pub(crate) display_url: String,
    pub(crate) destination: String,
    pub(crate) not_before_ms: Option<u64>,
    pub(crate) created_at_ms: u64,
    pub(crate) finished_at_ms: Option<u64>,
    #[serde(default)]
    pub(crate) media_variant_id: Option<String>,
    #[serde(default)]
    pub(crate) media_quality: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) torrent_policy: Option<TorrentPolicy>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) torrent_metadata_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub(crate) torrent_auto: bool,
    #[serde(flatten, default)]
    pub(crate) durable: RecordDurable,
    /// Absent for the person's own jobs, so a 0.1.0 file writes back
    /// unchanged.
    #[serde(default, skip_serializing_if = "Principal::is_user")]
    pub(crate) principal: Principal,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) approval: Option<Approval>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub(crate) size_approved: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub(crate) folder_approved: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub(crate) public_origin: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub(crate) provenance_marked: bool,
    #[serde(default, skip_serializing_if = "JobPriority::is_normal")]
    pub(crate) priority: JobPriority,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) max_bytes_per_second: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) multi_source: Option<MultiSourceSpec>,
    pub(crate) view: JobSnapshot,
}

#[cfg(test)]
pub(crate) fn save_persisted(path: &Path, state: &QueueState) -> io::Result<()> {
    write_queue(path, state, 0, 0)
}

/// The ledger and event log's file, beside the queue.
pub(crate) const ENGINE_FILE: &str = "engine-v1.json";

/// Reads the engine file. A missing or unreadable one starts empty: it only
/// holds replayable history and the recent command ledger, never a job.
pub(crate) fn load_engine(path: &Path) -> DurableEngine {
    File::open(path)
        .ok()
        .and_then(|file| serde_json::from_reader::<_, DurableEngine>(io::BufReader::new(file)).ok())
        .filter(|engine| engine.schema_version == ENGINE_SCHEMA_VERSION)
        .unwrap_or_default()
}

/// Writes JSON through a synced temporary file and a rename.
pub(crate) fn write_json_atomically(path: &Path, value: &impl Serialize) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let temporary = path.with_extension("json.new");
    let mut file = OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .open(&temporary)?;
    // Serialized first and written once, so a failed write is an error
    // rather than a short file that is synced and renamed into place.
    file.write_all(&serde_json::to_vec(value)?)?;
    file.sync_all()?;
    drop(file);
    fs::rename(&temporary, path)
}

#[cfg(test)]
pub(crate) fn write_queue(
    path: &Path,
    state: &QueueState,
    engine_generation: u64,
    engine_cursor: u64,
) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let queue = persisted_queue(state, engine_generation, engine_cursor);
    let temporary = path.with_extension("json.new");
    let backup = path.with_extension("json.bak");
    let mut file = OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .open(&temporary)?;
    // One write: straight into the file, serde's small writes cost a system
    // call each, about a millisecond per job on a long queue.
    let mut bytes = serde_json::to_vec_pretty(&queue)?;
    bytes.push(b'\n');
    file.write_all(&bytes)?;
    file.sync_all()?;
    drop(file);

    let _ = fs::remove_file(&backup);
    if path.exists() {
        fs::rename(path, &backup)?;
    }
    if let Err(error) = fs::rename(&temporary, path) {
        let _ = fs::rename(&backup, path);
        return Err(error);
    }
    Ok(())
}

/// What the queue file holds.
pub(crate) enum Loaded {
    Current(PersistedQueue),
    /// Written by a newer Fetchpath. Its records, when they can still be
    /// read, are only shown.
    Newer {
        version: Option<u64>,
        queue: Option<PersistedQueue>,
    },
    Corrupt,
    Missing,
}

#[cfg(test)]
impl Loaded {
    pub(crate) fn current(self) -> Option<PersistedQueue> {
        match self {
            Self::Current(queue) => Some(queue),
            _ => None,
        }
    }
}

/// What a queue file says about its format.
enum Version {
    Current,
    /// Newer than this build; the number when it is one this build can read.
    Newer(Option<u64>),
    /// Not a queue this build or a later one wrote: missing, corrupt, or 0.
    Unreadable,
}

fn version_of(text: &[u8]) -> Version {
    let Ok(value) = serde_json::from_slice::<serde_json::Value>(text) else {
        return Version::Unreadable;
    };
    match value.get("schemaVersion") {
        None | Some(serde_json::Value::Null) => Version::Unreadable,
        Some(version) => match version.as_u64() {
            Some(number) if (1..=u64::from(QUEUE_SCHEMA_VERSION)).contains(&number) => {
                Version::Current
            }
            Some(number) if number > u64::from(QUEUE_SCHEMA_VERSION) => {
                Version::Newer(Some(number))
            }
            Some(_) => Version::Unreadable,
            // A version written in a form this build does not use ("2", 2.5,
            // or beyond u64) can only come from a later build.
            None => Version::Newer(None),
        },
    }
}

/// Reads the queue, falling back to the backup when the queue is missing or
/// unreadable. A file from a newer build, in either place, decides (finding
/// F1): the session is then read-only, so neither file is ever replaced,
/// including a newer backup behind a queue an older build wrote over it.
#[cfg(test)]
fn load_json(path: &Path) -> io::Result<Loaded> {
    load_legacy_queue(path, false)
}

fn read_optional(candidate: &Path) -> io::Result<Option<Vec<u8>>> {
    match fs::read(candidate) {
        Ok(text) => Ok(Some(text)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn load_legacy_queue(path: &Path, initialized: bool) -> io::Result<Loaded> {
    let files = [
        read_optional(path)?,
        read_optional(&path.with_extension("json.bak"))?,
    ];
    for text in files.iter().flatten() {
        if let Version::Newer(version) = version_of(text)
            && !(initialized && is_migration_stub(text))
        {
            return Ok(Loaded::Newer {
                version,
                queue: serde_json::from_slice::<PersistedQueue>(text).ok(),
            });
        }
    }
    for text in files.iter().flatten() {
        if let Version::Current = version_of(text)
            && let Ok(queue) = serde_json::from_slice::<PersistedQueue>(text)
        {
            return Ok(Loaded::Current(queue));
        }
    }
    Ok(Loaded::Missing)
}

pub(crate) fn newer_queue_explanation(version: Option<u64>) -> String {
    let format = version.map_or(String::new(), |version| format!(" (format {version})"));
    format!(
        "Your download list was saved by a newer version of Fetchpath{format}. \
         This version shows it without changing it and starts nothing. \
         Install the newer version to keep using it; the list is kept as it is."
    )
}

#[cfg(test)]
fn persisted_queue(
    state: &QueueState,
    engine_generation: u64,
    engine_cursor: u64,
) -> PersistedQueue {
    PersistedQueue {
        schema_version: QUEUE_SCHEMA_VERSION,
        records: state.records.iter().map(persisted_record).collect(),
        engine_generation,
        engine_cursor,
    }
}

const STORE_VERSION: i64 = 1;
const DB_FILE: &str = "queue-v1.sqlite3";

/// A single writer, owned under the durable mutex. Cached records let unchanged
/// jobs avoid serialization and SQLite writes; the cache advances after COMMIT.
pub(crate) struct Store {
    connection: Connection,
    generation: Option<u64>,
    records: Vec<PersistedRecord>,
}

fn sql_error(error: rusqlite::Error) -> io::Error {
    io::Error::other(error)
}

pub(crate) fn database_path(path: &Path) -> std::path::PathBuf {
    path.with_file_name(DB_FILE)
}

impl Drop for Store {
    fn drop(&mut self) {
        let _ = self
            .connection
            .execute_batch("PRAGMA wal_checkpoint(TRUNCATE)");
    }
}

impl Store {
    fn read_queue(connection: &Connection) -> io::Result<PersistedQueue> {
        let mut statement = connection
            .prepare("SELECT id,position,body FROM jobs ORDER BY position")
            .map_err(sql_error)?;
        let rows = statement
            .query_map([], |row| row.get::<_, Vec<u8>>(2))
            .map_err(sql_error)?;
        let mut records = Vec::new();
        for row in rows {
            records.push(serde_json::from_slice(&row.map_err(sql_error)?).map_err(invalid_json)?);
        }
        let (generation, cursor) = connection
            .query_row(
                "SELECT generation,cursor FROM metadata WHERE id=1",
                [],
                |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
            )
            .map_err(sql_error)?;
        Ok(PersistedQueue {
            schema_version: QUEUE_SCHEMA_VERSION,
            records,
            engine_generation: u64::try_from(generation).map_err(|_| invalid_database())?,
            engine_cursor: u64::try_from(cursor).map_err(|_| invalid_database())?,
        })
    }

    fn read_engine(connection: &Connection, queue: &PersistedQueue) -> io::Result<DurableEngine> {
        let mut engine = DurableEngine {
            schema_version: ENGINE_SCHEMA_VERSION,
            generation: queue.engine_generation,
            cursor: queue.engine_cursor,
            ..Default::default()
        };
        let mut statement = connection
            .prepare("SELECT cursor,body FROM events ORDER BY cursor")
            .map_err(sql_error)?;
        for row in statement
            .query_map([], |row| row.get::<_, Vec<u8>>(1))
            .map_err(sql_error)?
        {
            engine
                .events
                .push_back(serde_json::from_slice(&row.map_err(sql_error)?).map_err(invalid_json)?);
        }
        let mut statement = connection
            .prepare("SELECT client_id,command_id,received_at,body FROM ledger ORDER BY rowid")
            .map_err(sql_error)?;
        for row in statement
            .query_map([], |row| row.get::<_, Vec<u8>>(3))
            .map_err(sql_error)?
        {
            engine
                .ledger
                .push(serde_json::from_slice(&row.map_err(sql_error)?).map_err(invalid_json)?);
        }
        Ok(engine)
    }

    pub(crate) fn commit(
        &mut self,
        state: &QueueState,
        engine: &DurableEngine,
        cutoff: i64,
    ) -> io::Result<()> {
        let mut same_order = state.records.len() == self.records.len();
        let mut changes = Vec::new();
        for (position, record) in state.records.iter().enumerate() {
            if let Some(saved) = self.records.get(position) {
                if saved.matches(record) {
                    continue;
                }
                same_order &= saved.id == record.id;
            }
            changes.push((position, persisted_record(record)));
        }
        let removed = if same_order {
            Vec::new()
        } else {
            let ids = state
                .records
                .iter()
                .map(|r| r.id.as_str())
                .collect::<std::collections::HashSet<_>>();
            self.records
                .iter()
                .filter(|r| !ids.contains(r.id.as_str()))
                .map(|r| r.id.clone())
                .collect()
        };
        self.commit_changes(changes, removed, state.records.len(), engine, cutoff)
    }

    fn commit_queue(&mut self, queue: PersistedQueue, engine: &DurableEngine) -> io::Result<()> {
        let ids = queue
            .records
            .iter()
            .map(|r| r.id.as_str())
            .collect::<std::collections::HashSet<_>>();
        let removed = self
            .records
            .iter()
            .filter(|r| !ids.contains(r.id.as_str()))
            .map(|r| r.id.clone())
            .collect();
        let count = queue.records.len();
        self.commit_changes(
            queue.records.into_iter().enumerate().collect(),
            removed,
            count,
            engine,
            ledger_cutoff(crate::now_ms()),
        )
    }

    fn commit_changes(
        &mut self,
        changes: Vec<(usize, PersistedRecord)>,
        removed: Vec<String>,
        count: usize,
        engine: &DurableEngine,
        cutoff: i64,
    ) -> io::Result<()> {
        let tx = self.connection.transaction().map_err(sql_error)?;
        {
            let mut upsert = tx.prepare_cached("INSERT INTO jobs(id,position,body) VALUES(?1,?2,?3) ON CONFLICT(id) DO UPDATE SET position=excluded.position,body=excluded.body").map_err(sql_error)?;
            for (position, record) in &changes {
                upsert
                    .execute(rusqlite::params![
                        record.id,
                        *position as i64,
                        serde_json::to_vec(record)?
                    ])
                    .map_err(sql_error)?;
            }
            for id in &removed {
                tx.execute("DELETE FROM jobs WHERE id=?1", [id])
                    .map_err(sql_error)?;
            }
            // The bounded replay window and ledger share the job transaction.
            tx.execute(
                "DELETE FROM events WHERE cursor < ?1",
                [sql_integer(
                    engine
                        .events
                        .front()
                        .map_or(engine.cursor.saturating_add(1), |e| e.event.cursor),
                )?],
            )
            .map_err(sql_error)?;
            let mut insert = tx
                .prepare_cached("INSERT OR IGNORE INTO events(cursor,body) VALUES(?1,?2)")
                .map_err(sql_error)?;
            for event in engine
                .events
                .iter()
                .filter(|e| self.generation.is_none_or(|g| e.generation > g))
            {
                insert
                    .execute(rusqlite::params![
                        sql_integer(event.event.cursor)?,
                        serde_json::to_vec(event)?
                    ])
                    .map_err(sql_error)?;
            }
            tx.execute("DELETE FROM ledger WHERE received_at < ?1", [cutoff])
                .map_err(sql_error)?;
            let mut insert = tx
                .prepare_cached("INSERT OR IGNORE INTO ledger(client_id,command_id,body,received_at) VALUES(?1,?2,?3,?4)")
                .map_err(sql_error)?;
            for entry in engine
                .ledger
                .iter()
                .filter(|e| self.generation.is_none_or(|g| e.generation > g))
            {
                let received_at = sql_integer(entry.received_at_ms)?;
                if received_at < cutoff {
                    continue;
                }
                insert
                    .execute(rusqlite::params![
                        entry.client_id.as_str(),
                        entry.command_id.as_str(),
                        serde_json::to_vec(entry)?,
                        received_at
                    ])
                    .map_err(sql_error)?;
            }
            tx.execute(
                "UPDATE metadata SET generation=?1,cursor=?2,initialized=1 WHERE id=1",
                rusqlite::params![sql_integer(engine.generation)?, sql_integer(engine.cursor)?],
            )
            .map_err(sql_error)?;
        }
        tx.commit().map_err(sql_error)?;
        self.generation = Some(engine.generation);
        for (position, record) in changes {
            if position < self.records.len() {
                self.records[position] = record;
            } else {
                self.records.push(record);
            }
        }
        self.records.truncate(count);
        Ok(())
    }
}

enum Database {
    Empty,
    Uninitialized,
    Newer(i64),
    Current(PersistedQueue, DurableEngine),
}

type OpenedStore = (Loaded, DurableEngine, Option<Store>);

pub(crate) fn open_store(path: &Path) -> io::Result<OpenedStore> {
    match open_store_inner(path) {
        Err(error) if corrupt_database(&error) => {
            Ok((Loaded::Corrupt, DurableEngine::default(), None))
        }
        result => result,
    }
}

fn corrupt_database(error: &io::Error) -> bool {
    if error.kind() == io::ErrorKind::InvalidData {
        return true;
    }
    match error
        .get_ref()
        .and_then(|error| error.downcast_ref::<rusqlite::Error>())
    {
        Some(rusqlite::Error::SqliteFailure(error, _)) => matches!(
            error.code,
            ErrorCode::NotADatabase | ErrorCode::DatabaseCorrupt | ErrorCode::Unknown
        ),
        Some(_) => true,
        None => false,
    }
}

fn open_store_inner(path: &Path) -> io::Result<OpenedStore> {
    let db = database_path(path);
    let exists = db.try_exists()?;
    let database = if exists {
        probe_database(&db)?
    } else {
        Database::Empty
    };
    if let Database::Newer(version) = database {
        return Ok((newer_store(version), DurableEngine::default(), None));
    }
    let initialized = matches!(database, Database::Current(..));
    let engine_path = path.with_file_name(ENGINE_FILE);
    let canonical_queue = path.with_file_name("queue-v1.json");
    let old_queue = path.with_file_name("queue.json");
    let mut queues = vec![path];
    for candidate in [&canonical_queue, &old_queue] {
        if !queues.contains(&candidate.as_path()) {
            queues.push(candidate);
        }
    }
    let mut legacy = Loaded::Missing;
    for candidate in &queues {
        let other = load_legacy_queue(candidate, initialized)?;
        if matches!(other, Loaded::Newer { .. }) {
            return Ok((other, DurableEngine::default(), None));
        }
        if matches!(legacy, Loaded::Missing) {
            legacy = other;
        }
    }
    for candidate in [&engine_path, &engine_path.with_extension("json.bak")] {
        if let Some(bytes) = read_optional(candidate)?
            && let Ok(value) = serde_json::from_slice::<serde_json::Value>(&bytes)
            && value.get("schemaVersion").is_some_and(|v| {
                v.as_u64()
                    .is_none_or(|v| v > u64::from(ENGINE_SCHEMA_VERSION))
            })
            && !(initialized && is_migration_stub(&bytes))
        {
            return Ok((
                Loaded::Newer {
                    version: None,
                    queue: None,
                },
                DurableEngine::default(),
                None,
            ));
        }
    }
    let (queue, engine) = match database {
        Database::Current(queue, engine) => (queue, engine),
        Database::Empty => {
            if exists {
                // Close out any empty WAL before replacing the database file.
                journal_mode(&connect(&db, OpenFlags::SQLITE_OPEN_READ_WRITE)?, "delete")?;
            }
            initialize_database(&db, legacy, &engine_path)?;
            match probe_database(&db)? {
                Database::Current(queue, engine) => (queue, engine),
                _ => return Err(invalid_database()),
            }
        }
        Database::Uninitialized => return Err(invalid_database()),
        Database::Newer(_) => unreachable!(),
    };
    let connection = connect(&db, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    journal_mode(&connection, "wal")?;
    let store = Store {
        connection,
        generation: Some(engine.generation),
        records: queue.records.clone(),
    };

    finish_legacy_migration(&queues, &canonical_queue, &engine_path)?;
    Ok((Loaded::Current(queue), engine, Some(store)))
}

fn connect(path: &Path, flags: OpenFlags) -> io::Result<Connection> {
    let connection = Connection::open_with_flags(path, flags).map_err(sql_error)?;
    connection
        .busy_timeout(Duration::from_secs(5))
        .map_err(sql_error)?;
    if flags.contains(OpenFlags::SQLITE_OPEN_READ_WRITE) {
        // Sync the WAL before acknowledging a transaction or broadcasting its cursors.
        connection
            .execute_batch("PRAGMA synchronous=FULL; PRAGMA secure_delete=ON;")
            .map_err(sql_error)?;
    }
    Ok(connection)
}

fn journal_mode(connection: &Connection, mode: &str) -> io::Result<()> {
    let actual: String = connection
        .pragma_update_and_check(None, "journal_mode", mode, |row| row.get(0))
        .map_err(sql_error)?;
    if actual != mode {
        return Err(io::Error::other(format!(
            "Could not set SQLite journal mode to {mode}"
        )));
    }
    Ok(())
}

fn probe_database(path: &Path) -> io::Result<Database> {
    // The bundled SQLite can rebuild a missing WAL index in the writable state
    // directory even through a read-only connection. Read the real WAL so an
    // uncheckpointed schema change participates in the version guard.
    let read = connect(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let version: i64 = read
        .pragma_query_value(None, "user_version", |r| r.get(0))
        .map_err(sql_error)?;
    if version > STORE_VERSION {
        return Ok(Database::Newer(version));
    }
    if version == 0
        && !read
            .query_row("SELECT EXISTS(SELECT 1 FROM sqlite_schema)", [], |row| {
                row.get::<_, bool>(0)
            })
            .map_err(sql_error)?
    {
        return Ok(Database::Empty);
    }
    if version != STORE_VERSION {
        return Err(invalid_database());
    }
    let (version, initialized): (i64, i64) = read
        .query_row(
            "SELECT schema_version, initialized FROM metadata WHERE id=1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .map_err(sql_error)?;
    if version > STORE_VERSION {
        return Ok(Database::Newer(version));
    }
    if version != STORE_VERSION || !(0..=1).contains(&initialized) {
        return Err(invalid_database());
    }
    if initialized == 0 {
        return Ok(Database::Uninitialized);
    }
    let queue = Store::read_queue(&read)?;
    let engine = Store::read_engine(&read, &queue)?;
    Ok(Database::Current(queue, engine))
}

fn newer_store(version: i64) -> Loaded {
    Loaded::Newer {
        version: u64::try_from(version).ok(),
        queue: None,
    }
}

fn invalid_json(error: serde_json::Error) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, error)
}

fn invalid_database() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "Invalid SQLite queue schema or contents",
    )
}

fn initialize_database(db: &Path, legacy: Loaded, engine_path: &Path) -> io::Result<()> {
    if let Some(parent) = db.parent() {
        fs::create_dir_all(parent)?;
    }
    let temporary = db.with_extension("sqlite3.new");
    // This name belongs only to initialization under the engine's state lock.
    // Discard an earlier interrupted attempt, including its rollback journal.
    remove_if_present(&temporary.with_extension("new-journal"))?;
    remove_if_present(&temporary)?;
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temporary)?;
    let connection = connect(&temporary, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    // Use the rollback journal until publication so the database can be
    // renamed as a single file after its committed connection closes.
    journal_mode(&connection, "delete")?;
    connection.execute_batch("BEGIN IMMEDIATE;
CREATE TABLE metadata(id INTEGER PRIMARY KEY CHECK(id=1),schema_version INTEGER NOT NULL,generation INTEGER NOT NULL,cursor INTEGER NOT NULL,initialized INTEGER NOT NULL);
INSERT INTO metadata VALUES(1,1,0,0,0);
CREATE TABLE jobs(id TEXT PRIMARY KEY,position INTEGER NOT NULL,body BLOB NOT NULL);
CREATE INDEX jobs_position ON jobs(position);
CREATE TABLE events(cursor INTEGER PRIMARY KEY,body BLOB NOT NULL);
CREATE TABLE ledger(client_id TEXT NOT NULL,command_id TEXT NOT NULL,body BLOB NOT NULL,received_at INTEGER NOT NULL,PRIMARY KEY(client_id,command_id));
CREATE INDEX ledger_received_at ON ledger(received_at);
PRAGMA user_version=1;
COMMIT;").map_err(sql_error)?;

    let (mut queue, engine) = match legacy {
        Loaded::Current(queue) => (queue, load_engine(engine_path)),
        _ => (
            PersistedQueue {
                schema_version: QUEUE_SCHEMA_VERSION,
                records: Vec::new(),
                engine_generation: 0,
                engine_cursor: 0,
            },
            DurableEngine::default(),
        ),
    };
    let (engine, _, seen) = engine.committed(queue.engine_generation, queue.engine_cursor);
    for record in &mut queue.records {
        if let Some(&(seq, revision)) = seen.jobs.get(&record.id)
            && seq > record.durable.last_seq
        {
            record.durable.last_seq = seq + 1;
            record.durable.job_revision = record.durable.job_revision.max(revision) + 1;
        }
    }
    let mut store = Store {
        connection,
        generation: None,
        records: Vec::new(),
    };
    store.commit_queue(queue, &engine)?;
    drop(store);
    publish_database(&temporary, db)
}

#[cfg(windows)]
fn publish_database(temporary: &Path, db: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::{
        MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW,
    };
    let source: Vec<_> = temporary.as_os_str().encode_wide().chain([0]).collect();
    let destination: Vec<_> = db.as_os_str().encode_wide().chain([0]).collect();
    // SAFETY: Both pointers refer to live, NUL-terminated UTF-16 paths.
    if unsafe {
        MoveFileExW(
            source.as_ptr(),
            destination.as_ptr(),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(not(windows))]
fn publish_database(temporary: &Path, db: &Path) -> io::Result<()> {
    fs::rename(temporary, db)?;
    let parent = db.parent().filter(|path| !path.as_os_str().is_empty());
    File::open(parent.unwrap_or(Path::new(".")))?.sync_all()
}

fn migration_stub() -> serde_json::Value {
    // Queue schema 2 was already readable by Fetchpath 0.4.
    serde_json::json!({"schemaVersion": QUEUE_SCHEMA_VERSION + 1, "migratedTo": DB_FILE})
}

fn is_migration_stub(bytes: &[u8]) -> bool {
    serde_json::from_slice::<serde_json::Value>(bytes).is_ok_and(|value| value == migration_stub())
}

fn finish_legacy_migration(
    queues: &[&Path],
    canonical_queue: &Path,
    engine: &Path,
) -> io::Result<()> {
    let mut has_legacy = false;
    for path in queues.iter().copied().chain([engine]) {
        if path.try_exists()? || path.with_extension("json.bak").try_exists()? {
            has_legacy = true;
            break;
        }
    }
    if has_legacy {
        disarm_legacy_files(queues, canonical_queue, QUEUE_SCHEMA_VERSION)?;
        disarm_legacy_files(&[engine], engine, ENGINE_SCHEMA_VERSION)?;
    } else {
        remove_if_present(&canonical_queue.with_extension("json.pre-sqlite"))?;
        remove_if_present(&engine.with_extension("json.pre-sqlite"))?;
    }
    Ok(())
}

fn disarm_legacy_files(paths: &[&Path], primary: &Path, version: u32) -> io::Result<()> {
    let backup = primary.with_extension("json.pre-sqlite");
    let already_disarmed = read_optional(primary)?.is_some_and(|bytes| is_migration_stub(&bytes));
    if !already_disarmed && !backup.try_exists()? {
        save_legacy_backup(paths, &backup, version)?;
    }
    let stub = migration_stub();
    // Publish the canonical stub last, so it also signals that cleanup can
    // finish after an interrupted migration.
    for path in paths
        .iter()
        .copied()
        .filter(|path| *path != primary)
        .chain([primary])
    {
        let bytes = read_optional(path)?;
        let previous = path.with_extension("json.bak");
        if (path == primary || bytes.is_some() || previous.try_exists()?)
            && !bytes.is_some_and(|bytes| is_migration_stub(&bytes))
        {
            write_json_atomically(path, &stub)?;
        }
        remove_if_present(&previous)?;
    }
    if already_disarmed {
        remove_if_present(&backup)?;
    }
    Ok(())
}

fn save_legacy_backup(paths: &[&Path], backup: &Path, version: u32) -> io::Result<()> {
    // Keep the first usable snapshot of each file type.
    for path in paths.iter().copied() {
        for candidate in [path, &path.with_extension("json.bak")] {
            if let Some(bytes) = read_optional(candidate)?
                && let Ok(mut value) = serde_json::from_slice::<serde_json::Value>(&bytes)
                && value["schemaVersion"]
                    .as_u64()
                    .is_some_and(|v| (1..=u64::from(version)).contains(&v))
            {
                strip_url_userinfo(&mut value);
                return write_json_atomically(backup, &value);
            }
        }
    }
    Ok(())
}

fn strip_url_userinfo(value: &mut serde_json::Value) {
    match value {
        serde_json::Value::String(text) => {
            if let Ok(mut url) = url::Url::parse(text)
                && (!url.username().is_empty() || url.password().is_some())
                && url.set_password(None).is_ok()
                && url.set_username("").is_ok()
            {
                *text = url.into();
            }
        }
        serde_json::Value::Array(items) => items.iter_mut().for_each(strip_url_userinfo),
        serde_json::Value::Object(fields) => fields.values_mut().for_each(strip_url_userinfo),
        _ => {}
    }
}

fn remove_if_present(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

#[cfg(test)]
pub(crate) fn load_persisted(path: &Path) -> io::Result<Loaded> {
    if database_path(path).exists() {
        return open_store(path).map(|(queue, _, _)| queue);
    }
    load_json(path)
}

fn persisted_record(record: &crate::QueueRecord) -> PersistedRecord {
    PersistedRecord {
        id: record.id.clone(),
        restart_url: record.restart_url.clone(),
        credential_ref: record.credential_ref.clone(),
        display_url: record.display_url.clone(),
        destination: record.destination.display().to_string(),
        not_before_ms: record.not_before_ms,
        created_at_ms: record.created_at_ms,
        finished_at_ms: record.finished_at_ms,
        media_variant_id: record.media_variant_id.clone(),
        media_quality: record.media_quality.clone(),
        torrent_policy: record.torrent_policy,
        torrent_metadata_sha256: record.torrent_metadata_sha256.clone(),
        torrent_auto: record.torrent_auto,
        durable: record.durable.clone(),
        principal: record.principal.clone(),
        approval: record.approval.clone(),
        size_approved: record.size_approved,
        folder_approved: record.folder_approved,
        public_origin: record.public_origin,
        provenance_marked: record.provenance_marked,
        priority: record.priority,
        max_bytes_per_second: record.max_bytes_per_second,
        multi_source: record.persisted_multi_source.clone(),
        view: record.view.clone(),
    }
}

impl PersistedRecord {
    fn matches(&self, record: &crate::QueueRecord) -> bool {
        self.id == record.id
            && self.restart_url == record.restart_url
            && self.credential_ref == record.credential_ref
            && self.display_url == record.display_url
            && std::ffi::OsStr::new(&self.destination) == record.destination.as_os_str()
            && self.not_before_ms == record.not_before_ms
            && self.created_at_ms == record.created_at_ms
            && self.finished_at_ms == record.finished_at_ms
            && self.media_variant_id == record.media_variant_id
            && self.media_quality == record.media_quality
            && self.torrent_policy == record.torrent_policy
            && self.torrent_metadata_sha256 == record.torrent_metadata_sha256
            && self.torrent_auto == record.torrent_auto
            && self.durable == record.durable
            && self.principal == record.principal
            && self.approval == record.approval
            && self.size_approved == record.size_approved
            && self.folder_approved == record.folder_approved
            && self.public_origin == record.public_origin
            && self.provenance_marked == record.provenance_marked
            && self.priority == record.priority
            && self.max_bytes_per_second == record.max_bytes_per_second
            && self.multi_source == record.persisted_multi_source
            && self.view == record.view
    }
}

fn sql_integer(value: u64) -> io::Result<i64> {
    i64::try_from(value).map_err(io::Error::other)
}
#[cfg(test)]
mod sqlite_tests {
    use super::*;

    fn fixture(dir: &Path, version: u32) -> PersistedQueue {
        let text = include_str!("../tests/fixtures/queue-0.1.0.json")
            .replace("{DIR}", &dir.display().to_string().replace('\\', "\\\\"));
        let mut queue: PersistedQueue = serde_json::from_str(&text).unwrap();
        queue.schema_version = version;
        queue
    }

    #[test]
    fn migrates_legacy_queues_and_engine_once_and_disarms_downgrades() {
        for (name, version) in [("queue.json", 1), ("queue-v1.json", 2)] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join(name);
            let mut queue = fixture(dir.path(), version);
            queue.engine_generation = 3;
            queue.engine_cursor = 7;
            queue.records[0].display_url =
                "https://legacy-user:legacy-secret@example.test/a".into();
            let original = serde_json::to_vec(&queue).unwrap();
            fs::write(&path, &original).unwrap();
            let engine = DurableEngine {
                schema_version: ENGINE_SCHEMA_VERSION,
                generation: 3,
                cursor: 7,
                ..Default::default()
            };
            let mut engine_json = serde_json::to_value(&engine).unwrap();
            engine_json["legacyUrl"] =
                serde_json::json!("https://legacy-user:legacy-secret@example.test/b");
            let engine_bytes = serde_json::to_vec(&engine_json).unwrap();
            fs::write(path.with_file_name(ENGINE_FILE), &engine_bytes).unwrap();
            fs::write(path.with_extension("json.bak"), &original).unwrap();
            let engine_path = path.with_file_name(ENGINE_FILE);
            fs::write(engine_path.with_extension("json.bak"), &engine_bytes).unwrap();
            let (loaded, engine, store) = open_store(&path).unwrap();
            assert_eq!(loaded.current().unwrap().records.len(), 14);
            assert_eq!(engine.cursor, 7);
            let mut store = store.unwrap();
            assert_eq!(
                store
                    .connection
                    .pragma_query_value(None, "journal_mode", |r| r.get::<_, String>(0))
                    .unwrap(),
                "wal"
            );
            let canonical = path.with_file_name("queue-v1.json");
            let queue_backup = canonical.with_extension("json.pre-sqlite");
            let engine_backup = engine_path.with_extension("json.pre-sqlite");
            for (backup, url) in [
                (&queue_backup, "https://example.test/a"),
                (&engine_backup, "https://example.test/b"),
            ] {
                let backup = fs::read_to_string(backup).unwrap();
                assert!(backup.contains(url));
                assert!(!backup.contains("legacy-user"));
                assert!(!backup.contains("legacy-secret"));
            }
            assert!(!path.with_extension("json.bak").exists());
            assert!(!engine_path.with_extension("json.bak").exists());
            assert!(matches!(load_json(&path).unwrap(), Loaded::Newer { .. }));
            assert!(matches!(
                load_json(&canonical).unwrap(),
                Loaded::Newer { .. }
            ));
            assert_eq!(
                fs::read(&engine_path).unwrap(),
                serde_json::to_vec(&migration_stub()).unwrap()
            );

            queue.records.clear();
            store.commit_queue(queue, &engine).unwrap();
            drop(store);
            let (loaded, _, store) = open_store(&path).unwrap();
            assert!(store.is_some(), "SQLite reopens read-write");
            assert!(
                loaded.current().unwrap().records.is_empty(),
                "old JSON must never resurrect deleted jobs"
            );
            assert!(!queue_backup.exists());
            assert!(!engine_backup.exists());
        }
    }

    #[test]
    fn newer_sqlite_versions_are_read_only_before_any_write() {
        for statement in [
            "PRAGMA user_version=999",
            "UPDATE metadata SET schema_version=999",
        ] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("queue-v1.json");
            let (_, _, store) = open_store(&path).unwrap();
            let store = store.unwrap();
            store.connection.execute_batch(statement).unwrap();
            drop(store);
            let before = fs::read(database_path(&path)).unwrap();
            let (loaded, _, store) = open_store(&path).unwrap();
            assert!(matches!(loaded, Loaded::Newer { .. }));
            assert!(store.is_none());
            assert_eq!(before, fs::read(database_path(&path)).unwrap());
        }
    }

    #[test]
    fn migration_stub_requires_an_initialized_sqlite_database() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("queue-v1.json");
        write_json_atomically(&path, &migration_stub()).unwrap();
        assert!(matches!(open_store(&path).unwrap().0, Loaded::Newer { .. }));
        assert!(!database_path(&path).exists());

        fs::remove_file(&path).unwrap();
        let (_, _, store) = open_store(&path).unwrap();
        let store = store.unwrap();
        store
            .connection
            .execute_batch("UPDATE metadata SET initialized=0")
            .unwrap();
        drop(store);
        write_json_atomically(&path, &migration_stub()).unwrap();
        assert!(matches!(open_store(&path).unwrap().0, Loaded::Newer { .. }));
    }

    #[test]
    fn a_future_legacy_backup_still_wins_over_the_migration_stub() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("queue-v1.json");
        drop(open_store(&path).unwrap());
        write_json_atomically(&path, &migration_stub()).unwrap();
        let backup = path.with_extension("json.bak");
        let future = serde_json::json!({"schemaVersion": 999, "future": true});
        write_json_atomically(&backup, &future).unwrap();
        let (loaded, _, store) = open_store(&path).unwrap();
        assert!(matches!(
            loaded,
            Loaded::Newer {
                version: Some(999),
                ..
            }
        ));
        assert!(store.is_none());
        assert_eq!(
            fs::read(backup).unwrap(),
            serde_json::to_vec(&future).unwrap()
        );
    }

    #[test]
    fn an_empty_database_and_interrupted_temp_file_can_be_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("queue-v1.json");
        let db = database_path(&path);
        File::create(&db).unwrap();
        let temporary = db.with_extension("sqlite3.new");
        fs::write(&temporary, b"interrupted creation").unwrap();
        write_json_atomically(&path, &fixture(dir.path(), 2)).unwrap();

        let (queue, _, store) = open_store(&path).unwrap();
        assert_eq!(queue.current().unwrap().records.len(), 14);
        assert!(store.is_some());
        assert!(!temporary.exists());
    }

    #[test]
    fn a_corrupt_or_unsupported_old_sqlite_queue_is_read_only_and_never_remigrated() {
        for malformed in [
            None,
            Some("CREATE TABLE unrelated(id INTEGER)"),
            Some("PRAGMA user_version=1; CREATE TABLE metadata(id INTEGER PRIMARY KEY)"),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("queue-v1.json");
            let db = database_path(&path);
            if let Some(statement) = malformed {
                Connection::open(&db)
                    .unwrap()
                    .execute_batch(statement)
                    .unwrap();
            } else {
                fs::write(&db, b"corrupt SQLite file").unwrap();
            }
            let legacy = serde_json::to_vec(&fixture(dir.path(), 2)).unwrap();
            fs::write(&path, &legacy).unwrap();
            let before = fs::read(&db).unwrap();

            let session = crate::Session::load(path.clone(), 1).unwrap();
            assert!(session.read_only().unwrap().contains("restore"));
            assert!(session.inner.lock().unwrap().records.is_empty());
            assert_eq!(fs::read(db).unwrap(), before);
            assert_eq!(fs::read(path).unwrap(), legacy);
        }
    }

    #[test]
    fn readonly_version_probe_uses_a_committed_wal_without_its_shm() {
        let original = tempfile::tempdir().unwrap();
        let original_path = original.path().join("queue-v1.json");
        let (_, _, store) = open_store(&original_path).unwrap();
        let store = store.unwrap();
        store
            .connection
            .execute_batch("PRAGMA wal_autocheckpoint=0; PRAGMA user_version=999")
            .unwrap();
        let orphaned = tempfile::tempdir().unwrap();
        let before = fs::read(database_path(&original_path)).unwrap();
        let path = orphaned.path().join("queue-v1.json");
        let db = database_path(&path);
        fs::write(&db, &before).unwrap();
        let wal = original.path().join("queue-v1.sqlite3-wal");
        let copied_wal = orphaned.path().join("queue-v1.sqlite3-wal");
        let wal_before = fs::read(wal).unwrap();
        fs::write(&copied_wal, &wal_before).unwrap();
        assert!(!orphaned.path().join("queue-v1.sqlite3-shm").exists());

        let (queue, _, writer) = open_store(&path).unwrap();
        assert!(matches!(
            queue,
            Loaded::Newer {
                version: Some(999),
                ..
            }
        ));
        assert!(writer.is_none());
        assert_eq!(fs::read(db).unwrap(), before);
        assert_eq!(fs::read(copied_wal).unwrap(), wal_before);
    }

    #[test]
    fn newer_engine_json_is_never_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("queue-v1.json");
        let engine = path.with_file_name(ENGINE_FILE);
        let original = br#"{"schemaVersion":999,"future":true}"#;
        fs::write(&engine, original).unwrap();
        assert!(matches!(open_store(&path).unwrap().0, Loaded::Newer { .. }));
        assert!(!database_path(&path).exists());
        assert_eq!(fs::read(engine).unwrap(), original);
    }

    #[test]
    fn sqlite_rollback_keeps_jobs_events_ledger_and_metadata_atomic() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("queue-v1.json");
        let (_, _, store) = open_store(&path).unwrap();
        let mut store = store.unwrap();
        store.connection.execute_batch("CREATE TRIGGER fail_commit BEFORE UPDATE ON metadata BEGIN SELECT RAISE(ABORT,'injected'); END;").unwrap();
        let engine = DurableEngine {
            generation: 1,
            cursor: 1,
            ..Default::default()
        };
        assert!(store.commit_queue(fixture(dir.path(), 2), &engine).is_err());
        assert!(store.records.is_empty());
        let queue = Store::read_queue(&store.connection).unwrap();
        assert!(queue.records.is_empty());
        assert_eq!(
            Store::read_engine(&store.connection, &queue)
                .unwrap()
                .generation,
            0
        );
        store
            .connection
            .execute_batch("DROP TRIGGER fail_commit")
            .unwrap();
        store.commit_queue(fixture(dir.path(), 2), &engine).unwrap();
        drop(store);
        assert_eq!(
            open_store(&path)
                .unwrap()
                .0
                .current()
                .unwrap()
                .records
                .len(),
            14
        );
    }

    #[test]
    fn sqlite_ledger_prunes_at_the_same_cutoff_after_clock_rewind() {
        use crate::durable::{LEDGER_RETENTION_MS, LedgerEntry};
        use fetchpath_protocol::{ClientId, CommandId, CommandResult};

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("queue-v1.json");
        let (_, _, writer) = open_store(&path).unwrap();
        let mut store = writer.unwrap();
        let state = QueueState::default();
        let entry = |received_at_ms, generation| LedgerEntry {
            client_id: ClientId::random(),
            command_id: CommandId::random(),
            fingerprint: "fixture".into(),
            received_at_ms,
            generation,
            result: CommandResult::Jobs { jobs: Vec::new() },
        };
        let mut engine = DurableEngine {
            generation: 1,
            ledger: vec![entry(100, 1), entry(200, 1), entry(300, 1)],
            ..Default::default()
        };
        store.commit(&state, &engine, ledger_cutoff(0)).unwrap();

        // The clock moved back after the entry at 300, then crossed the
        // retention boundary for 100. A new command can sort before 300.
        let cutoff = ledger_cutoff(LEDGER_RETENTION_MS as u64 + 200);
        engine.generation = 2;
        engine.ledger.push(entry(250, 2));
        engine.prune_ledger(cutoff);
        store.commit(&state, &engine, cutoff).unwrap();
        drop(store);

        let (_, reopened, _) = open_store(&path).unwrap();
        let times = |engine: DurableEngine| {
            engine
                .ledger
                .into_iter()
                .map(|entry| entry.received_at_ms)
                .collect::<Vec<_>>()
        };
        assert_eq!(times(engine), [200, 300, 250]);
        assert_eq!(times(reopened), [200, 300, 250]);
    }

    #[test]
    #[ignore = "latency gate: run alone with --ignored; shared CI runners exceed it"]
    fn five_thousand_job_commit_latency() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("queue-v1.json");
        let template = fixture(dir.path(), 2).records.remove(0);
        let mut state = QueueState::default();
        for n in 0..5_000 {
            let mut saved = template.clone();
            saved.id = format!("00000000-0000-4000-8000-{n:012}");
            state.records.push(crate::QueueRecord::restore(
                saved,
                1_800_000_000_000,
                None,
                None,
                None,
                &path,
            ));
        }
        let (_, _, store) = open_store(&path).unwrap();
        let mut store = store.unwrap();
        for (name, value) in [
            ("synchronous", 2),
            ("secure_delete", 1),
            ("busy_timeout", 5_000),
        ] {
            assert_eq!(
                store
                    .connection
                    .pragma_query_value(None, name, |r| r.get::<_, i64>(0))
                    .unwrap(),
                value
            );
        }
        let mut durable = crate::durable::Durable::default();
        durable.derive_events(&mut state.records, 1_800_000_000_000);
        durable.engine.generation = 1;
        store
            .commit(&state, &durable.engine, ledger_cutoff(1_800_000_000_000))
            .unwrap();
        let mut samples = Vec::new();
        for n in 0..120 {
            state.records[n % 5_000].not_before_ms = Some(n as u64);
            durable.derive_events(&mut state.records, 1_800_000_000_000 + n as u64);
            durable.engine.generation += 1;
            let start = std::time::Instant::now();
            store
                .commit(&state, &durable.engine, ledger_cutoff(1_800_000_000_000))
                .unwrap();
            samples.push(start.elapsed().as_secs_f64() * 1_000.0);
        }
        samples.sort_by(f64::total_cmp);
        let (p50, p95) = (samples[60], samples[114]);
        println!(
            "5,000-job Store::commit (one changed job, FULL WAL, secure_delete=ON): p50={p50:.3} ms p95={p95:.3} ms"
        );
        assert!(p95 < 5.0, "p95 {p95:.3} ms exceeds 5 ms");
    }
}
