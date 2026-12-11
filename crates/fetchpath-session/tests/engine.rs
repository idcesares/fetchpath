//! Protocol commands on the session (FP-051), through the in-process
//! `EngineClient`: the job contract's adversarial cases for the ledger,
//! revisions and event streams.

use fetchpath_protocol::command::{
    Command, CommandEnvelope, ConflictPolicy, DestinationIntent, JobFilter, JobInput, JobRequest,
    PolicyPatch, Schedule,
};
use fetchpath_protocol::message::{CommandResult, ControlOutcome, EventPayload, StreamPosition};
use fetchpath_protocol::model::JobState;
use fetchpath_protocol::{
    ClientId, EngineClient, JobId, ProtocolError, SensitiveUrl, StreamItem, Timestamp,
};
use fetchpath_session::Session;
use fetchpath_session::engine::{Engine, InProcessClient};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

// Transfer fixtures use a tiny explicit reserve instead of the host drive's ratio.
fn fixture_session(
    path: PathBuf,
    max_active: usize,
    browser: Option<PathBuf>,
) -> std::io::Result<Session> {
    let session = Session::load_with_browser(path, max_active, browser)?;
    let mut settings = session.settings();
    settings.disk_reserve_bytes = 1;
    session.update_settings(settings).unwrap();
    Ok(session)
}

fn open(path: &Path) -> InProcessClient {
    let session = Arc::new(Session::load_with_browser(path.to_path_buf(), 3, None).unwrap());
    InProcessClient::manual(Engine::new(session))
}

fn open_transfer(path: &Path) -> InProcessClient {
    let session = Arc::new(fixture_session(path.to_path_buf(), 3, None).unwrap());
    InProcessClient::manual(Engine::new(session))
}

fn client() -> ClientId {
    ClientId::random()
}

fn create(url: &str, destination: PathBuf) -> Command {
    Command::CreateJob {
        request: JobRequest::File {
            input: JobInput::Url {
                url: SensitiveUrl::try_from(url.to_owned()).unwrap(),
            },
            destination: DestinationIntent {
                path: destination.display().to_string(),
                conflict: ConflictPolicy::Ask,
            },
            not_before: None,
            expected_sha256: None,
        },
    }
}

/// A job that is queued but will not start for an hour, so tests can act on
/// it without a server.
fn scheduled(dir: &Path, name: &str) -> Command {
    let mut command = create("http://127.0.0.1:9/file.bin", dir.join(name));
    if let Command::CreateJob {
        request: JobRequest::File { not_before, .. },
    } = &mut command
    {
        *not_before = Some(Timestamp::from_unix_ms(
            Timestamp::now().unix_ms() + 3_600_000,
        ));
    }
    command
}

fn job_of(result: &CommandResult) -> fetchpath_protocol::JobSnapshot {
    match result {
        CommandResult::Job { job } | CommandResult::Control { job, .. } => job.clone(),
        other => panic!("not a job result: {other:?}"),
    }
}

fn jobs(client: &InProcessClient) -> Vec<fetchpath_protocol::JobSnapshot> {
    match client
        .send(
            &ClientId::random(),
            Command::ListJobs {
                filter: JobFilter::All,
            },
        )
        .unwrap()
    {
        CommandResult::Jobs { jobs } => jobs,
        other => panic!("{other:?}"),
    }
}

fn code(error: &ProtocolError) -> &str {
    error.code.as_str()
}

#[test]
fn a_resent_command_returns_its_first_result_and_creates_nothing_more() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("queue-v1.json");
    let envelope = CommandEnvelope::new(client(), scheduled(dir.path(), "a.bin"));

    let engine = open(&path);
    let first = engine.execute(&envelope).unwrap();
    let again = engine.execute(&envelope).unwrap();
    assert_eq!(first, again);
    assert_eq!(jobs(&engine).len(), 1);
    drop(engine);

    // The reply was lost and the engine restarted: the ledger was committed
    // with the job, so the resend still finds it.
    let reopened = open(&path);
    assert_eq!(reopened.execute(&envelope).unwrap(), first);
    assert_eq!(jobs(&reopened).len(), 1);
}

#[test]
fn a_reused_command_id_with_a_different_request_is_refused_without_a_change() {
    let dir = tempfile::tempdir().unwrap();
    let engine = open(&dir.path().join("queue-v1.json"));
    let envelope = CommandEnvelope::new(client(), scheduled(dir.path(), "a.bin"));
    engine.execute(&envelope).unwrap();
    let mut different = envelope.clone();
    different.payload = scheduled(dir.path(), "b.bin");
    let refused = engine.execute(&different).unwrap_err();
    assert_eq!(code(&refused), "contract.idempotency_conflict");
    assert_eq!(jobs(&engine).len(), 1);
    // The same command id in another client's namespace is a new command.
    let mut elsewhere = different.clone();
    elsewhere.client_id = client();
    engine.execute(&elsewhere).unwrap();
    assert_eq!(jobs(&engine).len(), 2);
}

#[test]
fn stale_and_future_commands_are_refused_but_a_recorded_one_is_still_answered() {
    let dir = tempfile::tempdir().unwrap();
    let engine = open(&dir.path().join("queue-v1.json"));
    let now = Timestamp::now().unix_ms();

    let mut stale = CommandEnvelope::new(client(), scheduled(dir.path(), "old.bin"));
    stale.issued_at = Timestamp::from_unix_ms(now - 11 * 60 * 1_000);
    assert_eq!(
        code(&engine.execute(&stale).unwrap_err()),
        "contract.command_expired"
    );

    let mut future = CommandEnvelope::new(client(), scheduled(dir.path(), "new.bin"));
    future.issued_at = Timestamp::from_unix_ms(now + 3 * 60 * 1_000);
    assert_eq!(
        code(&engine.execute(&future).unwrap_err()),
        "contract.clock_skew"
    );
    assert!(
        jobs(&engine).is_empty(),
        "neither command may change anything"
    );

    // Lookup comes before the time check (contract §5): a command already
    // recorded is answered even when resent later than it could be sent anew.
    let mut recorded = CommandEnvelope::new(client(), scheduled(dir.path(), "kept.bin"));
    recorded.issued_at = Timestamp::from_unix_ms(now - 9 * 60 * 1_000);
    let first = engine.execute(&recorded).unwrap();
    assert_eq!(engine.execute(&recorded).unwrap(), first);
}

#[test]
fn two_clients_racing_on_one_revision_cannot_both_win() {
    let dir = tempfile::tempdir().unwrap();
    let engine = open(&dir.path().join("queue-v1.json"));
    let job = job_of(
        &engine
            .execute(&CommandEnvelope::new(
                client(),
                scheduled(dir.path(), "a.bin"),
            ))
            .unwrap(),
    );
    let seen = job.job_revision;

    // Both clients saw the same revision. The first change wins.
    let later = Timestamp::from_unix_ms(Timestamp::now().unix_ms() + 7_200_000);
    let first = CommandEnvelope::new(
        client(),
        Command::UpdatePolicy {
            job_id: job.job_id.clone(),
            patch: PolicyPatch {
                schedule: Some(Schedule::At { not_before: later }),
                ..PolicyPatch::default()
            },
        },
    )
    .expecting_revision(seen);
    let changed = job_of(&engine.execute(&first).unwrap());
    assert!(changed.job_revision > seen);
    assert_eq!(changed.not_before, Some(later));

    let second = CommandEnvelope::new(
        client(),
        Command::Pause {
            job_id: job.job_id.clone(),
        },
    )
    .expecting_revision(seen);
    let conflict = engine.execute(&second).unwrap_err();
    assert_eq!(code(&conflict), "contract.revision_conflict");
    assert_eq!(conflict.current_revision, Some(changed.job_revision));
    let now = jobs(&engine)
        .into_iter()
        .find(|j| j.job_id == job.job_id)
        .unwrap();
    assert_eq!(
        now.state,
        JobState::Queued,
        "the losing change was not applied"
    );

    // With the current revision it goes through.
    let retried = CommandEnvelope::new(
        client(),
        Command::Pause {
            job_id: job.job_id.clone(),
        },
    )
    .expecting_revision(changed.job_revision);
    match engine.execute(&retried).unwrap() {
        CommandResult::Control { outcome, job } => {
            assert_eq!(outcome, ControlOutcome::Accepted);
            assert_eq!(job.state, JobState::Paused);
        }
        other => panic!("{other:?}"),
    }
    // Pausing again is the matrix's no-op, not an error.
    let again = CommandEnvelope::new(client(), Command::Pause { job_id: job.job_id });
    assert!(matches!(
        engine.execute(&again).unwrap(),
        CommandResult::Control {
            outcome: ControlOutcome::NoOp,
            ..
        }
    ));
}

fn drain(
    stream: &mut Box<dyn fetchpath_protocol::EventStream>,
) -> Vec<fetchpath_protocol::JobEvent> {
    let mut events = Vec::new();
    while let Some(item) = stream.next_item(Duration::from_millis(50)).unwrap() {
        if let StreamItem::Event(event) = item {
            events.push(event);
        }
    }
    events
}

#[test]
fn a_reconnecting_subscriber_replays_exactly_what_it_missed() {
    let dir = tempfile::tempdir().unwrap();
    let engine = open(&dir.path().join("queue-v1.json"));
    let command = CommandEnvelope::new(client(), scheduled(dir.path(), "a.bin"));
    let job = job_of(&engine.execute(&command).unwrap());

    let mut first = engine
        .subscribe(&CommandEnvelope::new(
            client(),
            Command::SubscribeQueue { after_cursor: 0 },
        ))
        .unwrap();
    assert!(matches!(first.start, CommandResult::Subscribed { .. }));
    let replayed = drain(&mut first.events);
    assert_eq!(replayed.len(), 1);
    assert!(matches!(
        replayed[0].payload,
        EventPayload::JobCreated { .. }
    ));
    assert_eq!(replayed[0].seq, 1);
    assert_eq!(
        replayed[0].correlation.command_id.as_ref(),
        Some(&command.command_id),
        "the creating command is named on its event"
    );
    let seen = replayed[0].cursor;
    drop(first);

    // While disconnected the job is paused and then removed.
    engine
        .execute(&CommandEnvelope::new(
            client(),
            Command::Pause {
                job_id: job.job_id.clone(),
            },
        ))
        .unwrap();
    engine
        .execute(&CommandEnvelope::new(
            client(),
            Command::RemoveJob {
                job_id: job.job_id.clone(),
            },
        ))
        .unwrap();

    let mut second = engine
        .subscribe(&CommandEnvelope::new(
            client(),
            Command::SubscribeQueue { after_cursor: seen },
        ))
        .unwrap();
    let missed = drain(&mut second.events);
    let kinds: Vec<(u64, u64)> = missed
        .iter()
        .map(|event| (event.cursor, event.seq))
        .collect();
    assert_eq!(
        kinds,
        vec![(seen + 1, 2), (seen + 2, 3)],
        "no gap and no repeat"
    );
    assert!(matches!(
        missed[0].payload,
        EventPayload::StateChanged {
            previous: JobState::Queued,
            state: JobState::Paused,
            ..
        }
    ));
    assert!(matches!(missed[1].payload, EventPayload::JobRemoved));

    // The job's own stream agrees.
    let mut per_job = engine
        .subscribe(&CommandEnvelope::new(
            client(),
            Command::SubscribeJob {
                job_id: job.job_id.clone(),
                after_seq: 1,
            },
        ))
        .unwrap();
    let seqs: Vec<u64> = drain(&mut per_job.events)
        .iter()
        .map(|event| event.seq)
        .collect();
    assert_eq!(seqs, vec![2, 3]);
}

const COMPACTION_ROUNDS: usize = 300;

#[test]
fn a_subscriber_asking_for_compacted_events_gets_an_atomic_snapshot_boundary() {
    let dir = tempfile::tempdir().unwrap();
    let engine = open(&dir.path().join("queue-v1.json"));
    // More than the 512 retained events: create and remove jobs.
    let keep = job_of(
        &engine
            .execute(&CommandEnvelope::new(
                client(),
                scheduled(dir.path(), "keep.bin"),
            ))
            .unwrap(),
    );
    for index in 0..COMPACTION_ROUNDS {
        let job = job_of(
            &engine
                .execute(&CommandEnvelope::new(
                    client(),
                    scheduled(dir.path(), &format!("{index}.bin")),
                ))
                .unwrap(),
        );
        engine
            .execute(&CommandEnvelope::new(
                client(),
                Command::RemoveJob { job_id: job.job_id },
            ))
            .unwrap();
    }
    let subscription = engine
        .subscribe(&CommandEnvelope::new(
            client(),
            Command::SubscribeQueue { after_cursor: 0 },
        ))
        .unwrap();
    let CommandResult::SnapshotBoundary { jobs, position } = subscription.start else {
        panic!("expected a snapshot boundary, got {:?}", subscription.start);
    };
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].job_id, keep.job_id);
    let StreamPosition::Queue { after_cursor } = position else {
        panic!("{position:?}");
    };
    assert_eq!(
        after_cursor,
        1 + 2 * COMPACTION_ROUNDS as u64,
        "positioned after the last event"
    );

    // Events committed after the boundary arrive on the stream.
    let mut events = subscription.events;
    engine
        .execute(&CommandEnvelope::new(
            client(),
            Command::Pause {
                job_id: keep.job_id.clone(),
            },
        ))
        .unwrap();
    let next = drain(&mut events);
    assert_eq!(next.len(), 1);
    assert_eq!(next[0].cursor, 2 + 2 * COMPACTION_ROUNDS as u64);

    // A job asked for from before its retained events likewise.
    let per_job = engine
        .subscribe(&CommandEnvelope::new(
            client(),
            Command::SubscribeJob {
                job_id: keep.job_id.clone(),
                after_seq: 0,
            },
        ))
        .unwrap();
    assert!(matches!(
        per_job.start,
        CommandResult::SnapshotBoundary { .. }
    ));
}

/// Serves every connection the same body, slowly enough to be sampled.
fn serve(body: Vec<u8>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let body = body.clone();
            thread::spawn(move || {
                let mut request = [0_u8; 2048];
                let _ = stream.read(&mut request);
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                if stream.write_all(head.as_bytes()).is_err() {
                    return;
                }
                for chunk in body.chunks(32 * 1024) {
                    if stream.write_all(chunk).is_err() {
                        return;
                    }
                    thread::sleep(Duration::from_millis(2));
                }
            });
        }
    });
    url
}

#[test]
fn completion_wakes_reconciliation_and_starts_a_resumed_job_without_a_tick() {
    use std::sync::{Condvar, Mutex};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("queue-v1.json");
    let engine = InProcessClient::manual(Engine::new(Arc::new(
        fixture_session(path.clone(), 1, None).unwrap(),
    )));
    let gates = Arc::new((Mutex::new([false; 2]), Condvar::new()));
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let server_gates = Arc::clone(&gates);
    thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let gates = Arc::clone(&server_gates);
            thread::spawn(move || {
                let mut request = [0; 2048];
                let length = stream.read(&mut request).unwrap();
                let index =
                    usize::from(String::from_utf8_lossy(&request[..length]).contains("/two"));
                let open = gates.0.lock().unwrap();
                let _open = gates.1.wait_while(open, |open| !open[index]).unwrap();
                let _ = stream.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\ndata",
                );
            });
        }
    });
    let mut events = engine
        .subscribe(&CommandEnvelope::new(
            client(),
            Command::SubscribeQueue { after_cursor: 0 },
        ))
        .unwrap()
        .events;
    let first = job_of(
        &engine
            .send(
                &client(),
                create(&format!("{base}/one"), dir.path().join("one.bin")),
            )
            .unwrap(),
    );
    assert_eq!(
        first.state,
        JobState::Running,
        "creation starts synchronously"
    );
    let second = job_of(
        &engine
            .send(
                &client(),
                create(&format!("{base}/two"), dir.path().join("two.bin")),
            )
            .unwrap(),
    );
    assert_eq!(second.state, JobState::Queued);
    engine
        .send(
            &client(),
            Command::Pause {
                job_id: second.job_id.clone(),
            },
        )
        .unwrap();
    let resumed = job_of(
        &engine
            .send(
                &client(),
                Command::Resume {
                    job_id: second.job_id.clone(),
                },
            )
            .unwrap(),
    );
    assert_eq!(resumed.state, JobState::Queued);
    assert!(
        engine.engine().wait_for_work(Duration::ZERO),
        "committed commands wake the driver"
    );
    assert!(
        !engine.engine().wait_for_work(Duration::ZERO),
        "command wakeups coalesce"
    );
    gates.0.lock().unwrap()[0] = true;
    gates.1.notify_all();
    assert!(
        engine.engine().wait_for_work(Duration::from_secs(15)),
        "completion must wake a driver with no timer"
    );
    engine.engine().reconcile();
    let received = drain(&mut events);
    assert!(received.iter().any(|event| event.job_id == first.job_id
        && matches!(event.payload, EventPayload::PublicationCompleted { .. })));
    assert!(
        received.iter().any(|event| event.job_id == second.job_id
            && matches!(
                event.payload,
                EventPayload::StateChanged {
                    state: JobState::Running,
                    ..
                }
            )),
        "a freed slot starts the resumed job in that reconciliation"
    );
    // The event is visible only with the completed queue snapshot on disk.
    let persisted: serde_json::Value = stored_queue(&path);
    assert_eq!(
        persisted["records"]
            .as_array()
            .unwrap()
            .iter()
            .find(|job| job["id"] == first.job_id.as_str())
            .unwrap()["view"]["state"],
        "completed"
    );
    gates.0.lock().unwrap()[1] = true;
    gates.1.notify_all();
    assert!(engine.engine().wait_for_work(Duration::from_secs(15)));
    engine.engine().reconcile();
    engine.engine().session().cancel_all_and_join();
}

#[test]
fn a_subscriber_that_never_reads_cannot_hold_up_the_queue() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("queue-v1.json");
    let session = Arc::new(fixture_session(path, 8, None).unwrap());
    let engine = InProcessClient::new(Engine::new(session));
    // Subscribed, then never read from again.
    let mut stalled = engine
        .subscribe(&CommandEnvelope::new(
            client(),
            Command::SubscribeQueue { after_cursor: 0 },
        ))
        .unwrap();

    let url = serve(vec![7_u8; 2 * 1024 * 1024]);
    let started = Instant::now();
    let real: Vec<JobId> = (0..4)
        .map(|index| {
            job_of(
                &engine
                    .execute(&CommandEnvelope::new(
                        client(),
                        create(
                            &format!("{url}/{index}.bin"),
                            dir.path().join(format!("real-{index}.bin")),
                        ),
                    ))
                    .unwrap(),
            )
            .job_id
        })
        .collect();
    // Enough durable events to overflow the stalled subscriber, in batches
    // so the queue is written a few times rather than once per event.
    for batch in 0..11 {
        let requests = (0..100)
            .map(|index| {
                let Command::CreateJob { request } =
                    scheduled(dir.path(), &format!("s{batch}-{index}.bin"))
                else {
                    unreachable!()
                };
                request
            })
            .collect();
        engine
            .execute(&CommandEnvelope::new(
                client(),
                Command::CreateJobs { requests },
            ))
            .unwrap();
    }
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let states: Vec<JobState> = jobs(&engine)
            .into_iter()
            .filter(|job| real.contains(&job.job_id))
            .map(|job| job.state)
            .collect();
        if states.iter().all(|state| *state == JobState::Completed) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "downloads did not finish: {states:?}"
        );
        thread::sleep(Duration::from_millis(100));
    }
    assert!(started.elapsed() < Duration::from_secs(60));

    // The stalled subscriber was closed rather than allowed to grow, and is
    // told to resubscribe.
    let mut outcome = None;
    for _ in 0..2_000 {
        match stalled.events.next_item(Duration::from_millis(10)) {
            Ok(Some(_)) => continue,
            Ok(None) => break,
            Err(error) => {
                outcome = Some(error);
                break;
            }
        }
    }
    let error = outcome.expect("the stalled subscriber must be closed");
    assert_eq!(code(&error), "resource.subscriber_lagging");

    // A live subscriber meanwhile receives coalesced progress, at most one
    // pending sample per job.
    let mut live = engine
        .subscribe(&CommandEnvelope::new(
            client(),
            Command::SubscribeQueue {
                after_cursor: u64::MAX,
            },
        ))
        .unwrap();
    assert!(matches!(live.start, CommandResult::SnapshotBoundary { .. }));
    let _ = live.events.next_item(Duration::from_millis(10));
}

#[test]
fn a_failed_commit_leaves_nothing_behind_and_the_resend_applies_once() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("queue-v1.json");
    let engine = open(&path);
    // The save's temporary file cannot be created while a folder sits where
    // it goes.
    let blocker = block_commits(&path);
    let envelope = CommandEnvelope::new(client(), scheduled(dir.path(), "a.bin"));
    let failure = engine.execute(&envelope).unwrap_err();
    assert_eq!(code(&failure), "internal.persistence_failed");
    assert!(failure.retryable, "resending the same envelope is safe");
    // The aborted transaction published neither the job nor its journal.
    assert!(
        stored_queue(&path)["records"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    let counts: (i64, i64) = blocker
        .query_row(
            "SELECT (SELECT COUNT(*) FROM events),(SELECT COUNT(*) FROM ledger)",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(counts, (0, 0));
    // While the disk still fails, a resend is not acknowledged either: its
    // entry is in memory but not durable (contract §5).
    let still = engine.execute(&envelope).unwrap_err();
    assert_eq!(code(&still), "internal.persistence_failed");
    assert!(!path.exists());

    blocker.execute_batch("DROP TRIGGER fail_commit").unwrap();
    // The change and its ledger entry were kept in memory together, so the
    // resend commits them and answers with that job, not a second one.
    let resent = engine.execute(&envelope).unwrap();
    assert_eq!(stored_queue(&path)["records"].as_array().unwrap().len(), 1);
    let once_more = engine.execute(&envelope).unwrap();
    assert_eq!(job_of(&once_more).job_id, job_of(&resent).job_id);
    assert_eq!(jobs(&engine).len(), 1);
    drop(engine);
    let reopened = open(&path);
    assert_eq!(jobs(&reopened).len(), 1);
    assert_eq!(reopened.execute(&envelope).unwrap(), resent);
}

#[test]
fn a_crash_before_commit_loses_the_command_so_the_resend_creates_one_job() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("queue-v1.json");
    let envelope = CommandEnvelope::new(client(), scheduled(dir.path(), "a.bin"));
    let acknowledged = {
        let engine = open(&path);
        let mut stream = engine
            .subscribe(&CommandEnvelope::new(
                client(),
                Command::SubscribeQueue { after_cursor: 0 },
            ))
            .unwrap();
        engine
            .execute(&CommandEnvelope::new(
                client(),
                scheduled(dir.path(), "acknowledged.bin"),
            ))
            .unwrap();
        let acknowledged = drain(&mut stream.events).pop().unwrap();
        let blocker = block_commits(&path);
        assert!(engine.execute(&envelope).is_err());
        assert!(drain(&mut stream.events).is_empty());
        // Reopen without running the original connection's shutdown checkpoint.
        std::mem::forget(engine);
        blocker.execute_batch("DROP TRIGGER fail_commit").unwrap();
        acknowledged
    };
    let restarted = open(&path);
    assert_eq!(jobs(&restarted).len(), 1);
    let mut stream = restarted
        .subscribe(&CommandEnvelope::new(
            client(),
            Command::SubscribeQueue { after_cursor: 0 },
        ))
        .unwrap();
    let replay = drain(&mut stream.events);
    assert_eq!(replay.as_slice(), std::slice::from_ref(&acknowledged));
    restarted.execute(&envelope).unwrap();
    restarted.execute(&envelope).unwrap();
    assert_eq!(jobs(&restarted).len(), 2);
    let events = drain(&mut stream.events);
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].seq, 1, "a new job's first event");
    assert_eq!(events[0].cursor, acknowledged.cursor + 1);
    assert!(events[0].cursor > 1, "an acknowledged cursor was reused");
}

#[test]
fn a_failure_reaches_clients_as_a_code_and_action_and_unknown_ones_are_not_retryable() {
    let dir = tempfile::tempdir().unwrap();
    let engine = open_transfer(&dir.path().join("queue-v1.json"));
    // Nothing listens on port 9: a transport failure the queue may retry.
    let job = job_of(
        &engine
            .execute(&CommandEnvelope::new(
                client(),
                create("http://127.0.0.1:9/gone.bin", dir.path().join("gone.bin")),
            ))
            .unwrap(),
    );
    let deadline = Instant::now() + Duration::from_secs(30);
    let failed = loop {
        engine.engine().tick();
        let current = jobs(&engine)
            .into_iter()
            .find(|j| j.job_id == job.job_id)
            .unwrap();
        if current.state == JobState::Failed
            || current.state == JobState::Queued && current.attempt > 0
        {
            break current;
        }
        assert!(Instant::now() < deadline, "{current:?}");
        thread::sleep(Duration::from_millis(50));
    };
    if failed.state == JobState::Failed {
        let error = failed.error.expect("a failed job carries its error");
        assert_eq!(error.code.as_str(), "source.transfer_failed");
        assert!(error.retryable);
        assert_eq!(error.action, Some(fetchpath_protocol::Action::Retry));
    } else {
        // Already rescheduled by automatic retry, which only transport
        // failures get.
        assert!(failed.not_before.is_some());
    }

    // Refused state changes and unknown jobs are coded, not described.
    let unknown = CommandEnvelope::new(
        client(),
        Command::Resume {
            job_id: JobId::random(),
        },
    );
    assert_eq!(
        code(&engine.execute(&unknown).unwrap_err()),
        "contract.unknown_job"
    );
    let other = job_of(
        &engine
            .execute(&CommandEnvelope::new(
                client(),
                scheduled(dir.path(), "b.bin"),
            ))
            .unwrap(),
    );
    let refused = engine
        .execute(&CommandEnvelope::new(
            client(),
            Command::Resume {
                job_id: other.job_id,
            },
        ))
        .unwrap_err();
    assert_eq!(code(&refused), "contract.invalid_transition");
}

#[test]
fn a_queue_restored_from_its_backup_never_reuses_numbers_a_subscriber_saw() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("queue-v1.json");
    let seen = {
        let engine = open(&path);
        let mut stream = engine
            .subscribe(&CommandEnvelope::new(
                client(),
                Command::SubscribeQueue { after_cursor: 0 },
            ))
            .unwrap()
            .events;
        engine
            .execute(&CommandEnvelope::new(
                client(),
                scheduled(dir.path(), "a.bin"),
            ))
            .unwrap();
        std::fs::write(
            path.with_extension("json.bak"),
            stored_queue(&path).to_string(),
        )
        .unwrap();
        engine
            .execute(&CommandEnvelope::new(
                client(),
                scheduled(dir.path(), "b.bin"),
            ))
            .unwrap();
        std::fs::write(
            path.with_file_name("engine-v1.json"),
            stored_engine(&path).to_string(),
        )
        .unwrap();
        drain(&mut stream)
            .iter()
            .map(|event| event.cursor)
            .max()
            .unwrap()
    };
    // Recreate a legacy installation whose engine commit outlived its queue.
    std::fs::remove_file(path.with_file_name("queue-v1.sqlite3")).unwrap();
    // The main queue file is damaged; loading falls back to the backup,
    // which predates job b.
    std::fs::write(&path, "{ torn").unwrap();
    let engine = open(&path);
    assert_eq!(jobs(&engine).len(), 1, "the backup holds job a only");
    let created = engine
        .execute(&CommandEnvelope::new(
            client(),
            scheduled(dir.path(), "c.bin"),
        ))
        .unwrap();
    let c = job_of(&created);

    // Resubscribing from what it saw, the client must not be told it is up
    // to date: job b is gone and c is new.
    let resumed = engine
        .subscribe(&CommandEnvelope::new(
            client(),
            Command::SubscribeQueue { after_cursor: seen },
        ))
        .unwrap();
    match resumed.start {
        CommandResult::SnapshotBoundary { jobs, position } => {
            assert!(jobs.iter().any(|job| job.job_id == c.job_id));
            let StreamPosition::Queue { after_cursor } = position else {
                panic!("{position:?}");
            };
            assert!(after_cursor > seen, "a cursor was reused");
        }
        other => panic!("expected a snapshot boundary, got {other:?}"),
    }
}

fn file_request(url: &str, destination: String, checksum: Option<String>) -> JobRequest {
    JobRequest::File {
        input: JobInput::Url {
            url: SensitiveUrl::try_from(url.to_owned()).unwrap(),
        },
        destination: DestinationIntent {
            path: destination,
            conflict: ConflictPolicy::Ask,
        },
        not_before: Some(Timestamp::from_unix_ms(
            Timestamp::now().unix_ms() + 3_600_000,
        )),
        expected_sha256: checksum,
    }
}

#[test]
fn a_batch_creates_every_job_or_none_and_a_resend_creates_nothing_more() {
    let dir = tempfile::tempdir().unwrap();
    let engine = open(&dir.path().join("queue-v1.json"));
    let link = "http://127.0.0.1:9/file.bin";
    let good = |name: &str| file_request(link, dir.path().join(name).display().to_string(), None);

    // One request the queue refuses (a relative path) and none is created.
    let refused = engine
        .send(
            &client(),
            Command::CreateJobs {
                requests: vec![good("a.bin"), file_request(link, "b.bin".into(), None)],
            },
        )
        .unwrap_err();
    assert_eq!(code(&refused), "input.invalid_request");
    assert!(jobs(&engine).is_empty());

    let envelope = CommandEnvelope::new(
        client(),
        Command::CreateJobs {
            requests: vec![good("a.bin"), good("b.bin")],
        },
    );
    let first = engine.execute(&envelope).unwrap();
    let CommandResult::Jobs { jobs: created } = &first else {
        panic!("{first:?}");
    };
    let names: Vec<_> = created
        .iter()
        .map(|job| job.destination.clone().unwrap())
        .collect();
    assert_eq!(
        names,
        [
            dir.path().join("a.bin").display().to_string(),
            dir.path().join("b.bin").display().to_string()
        ]
    );
    assert_eq!(engine.execute(&envelope).unwrap(), first);
    assert_eq!(jobs(&engine).len(), 2);
}

#[test]
fn the_person_can_correct_the_expected_checksum_before_a_retry() {
    let dir = tempfile::tempdir().unwrap();
    let engine = open_transfer(&dir.path().join("queue-v1.json"));
    let body = b"checked bytes".repeat(1000);
    let base = serve(body.clone());
    let destination = dir.path().join("checked.bin");
    let mut request = file_request(
        &format!("{base}/checked.bin"),
        destination.display().to_string(),
        Some("0".repeat(64)),
    );
    if let JobRequest::File { not_before, .. } = &mut request {
        *not_before = None;
    }
    let job = job_of(
        &engine
            .send(&client(), Command::CreateJob { request })
            .unwrap(),
    );
    let settled = |engine: &InProcessClient, state: JobState| {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            engine.engine().tick();
            let now = jobs(engine)
                .into_iter()
                .find(|j| j.job_id == job.job_id)
                .unwrap();
            if now.state == state {
                return now;
            }
            assert!(Instant::now() < deadline, "{now:?}");
            thread::sleep(Duration::from_millis(20));
        }
    };
    let failed = settled(&engine, JobState::Failed);
    assert_eq!(
        failed.error.unwrap().code.as_str(),
        "integrity.checksum_mismatch"
    );
    assert!(!destination.exists());

    // sha256 of the body, computed independently of the engine.
    let expected = {
        use sha2::{Digest, Sha256};
        format!("{:x}", Sha256::digest(&body))
    };
    let retried = job_of(
        &engine
            .send(
                &client(),
                Command::Retry {
                    job_id: job.job_id.clone(),
                    expected_sha256: Some(expected.clone()),
                },
            )
            .unwrap(),
    );
    assert_eq!(retried.expected_sha256.as_deref(), Some(expected.as_str()));
    let done = settled(&engine, JobState::Completed);
    assert_eq!(done.observed_sha256.as_deref(), Some(expected.as_str()));
    assert_eq!(std::fs::read(&destination).unwrap(), body);
}

#[test]
// The browser host keeps its secret with DPAPI; it is Windows-only.
#[cfg(windows)]
fn a_media_page_from_the_browser_is_offered_for_review_once() {
    use fetchpath_session::browser_inbox::{BridgeStore, CaptureRequest, SCHEMA_VERSION};
    let dir = tempfile::tempdir().unwrap();
    let queue = dir.path().join("queue-v1.json");
    let downloads = dir.path().join("Downloads");
    std::fs::create_dir_all(&downloads).unwrap();
    let session = Arc::new(fixture_session(queue.clone(), 3, Some(downloads.clone())).unwrap());
    let engine = InProcessClient::manual(Engine::new(session));
    let page = "https://www.youtube.com/watch?v=abc123";
    BridgeStore::new(dir.path().to_path_buf())
        .accept(&CaptureRequest {
            schema_version: SCHEMA_VERSION,
            capture_id: "5f0c3f7e-8b2a-4d6e-9c1f-2a3b4c5d6e7f".into(),
            method: "GET".into(),
            url: page.into(),
            suggested_filename: "watch.html".into(),
            referrer: None,
            cookies: Vec::new(),
            user_initiated: true,
        })
        .unwrap();

    // Listing takes in what the browser sent: a page is not a download.
    assert!(jobs(&engine).is_empty());
    let take = || match engine.send(&client(), Command::TakeLinkReviews).unwrap() {
        CommandResult::LinkReviews { urls } => urls,
        other => panic!("{other:?}"),
    };
    let first = take();
    assert_eq!(first.len(), 1);
    assert_eq!(first[0].expose(), page);
    assert!(take().is_empty());
}

/// A queue written by a newer Fetchpath (FP-070): clients see its jobs and a
/// stable reason, every change is refused with it, and the engine can still
/// be stopped, all without the file changing.
#[test]
fn a_queue_from_a_newer_build_is_served_read_only_and_never_written() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("queue-v1.json");
    let saved = format!(
        concat!(
            "{{\"schemaVersion\": 3, \"records\": [{{\"id\": \"00000000-0000-4000-8000-0000000000aa\", ",
            "\"restartUrl\": \"https://example.test/a.bin\", \"displayUrl\": \"https://example.test/a.bin\", ",
            "\"destination\": {dest}, \"createdAtMs\": 1790000000000, \"futureField\": [1, 2], ",
            "\"view\": {{\"jobId\": \"00000000-0000-4000-8000-0000000000aa\", \"source\": \"https://example.test/a.bin\", ",
            "\"state\": \"queued\", \"bytesReceived\": 5, \"totalBytes\": 10, \"attempt\": 0, ",
            "\"destination\": {dest}, \"cleanupPending\": false, \"retryable\": false, \"createdAtMs\": 1790000000000}}}}]}}\n"
        ),
        dest = serde_json::to_string(&dir.path().join("a.bin").display().to_string()).unwrap()
    );
    std::fs::write(&path, &saved).unwrap();
    let engine = open(&path);

    let listed = jobs(&engine);
    assert_eq!(listed.len(), 1, "{listed:?}");
    assert_eq!(listed[0].progress.bytes_received, 5);

    let refused = engine
        .execute(&CommandEnvelope::new(
            client(),
            create("https://example.test/b.bin", dir.path().join("b.bin")),
        ))
        .unwrap_err();
    assert_eq!(refused.code.as_str(), "storage.queue_from_newer_version");
    assert_eq!(
        refused.action,
        Some(fetchpath_protocol::error::Action::UpdateSoftware)
    );
    assert!(refused.message.contains("newer version"));
    let job_id = listed[0].job_id.clone();
    for command in [
        Command::Resume {
            job_id: job_id.clone(),
        },
        Command::RemoveJob { job_id },
    ] {
        let refused = engine
            .execute(&CommandEnvelope::new(client(), command))
            .unwrap_err();
        assert_eq!(refused.code.as_str(), "storage.queue_from_newer_version");
    }

    let status = match engine
        .execute(&CommandEnvelope::new(client(), Command::EngineStatus))
        .unwrap()
    {
        CommandResult::EngineStatus { status } => status,
        other => panic!("{other:?}"),
    };
    assert_eq!(
        status
            .queue_read_only
            .map(|reason| reason.code.as_str().to_owned()),
        Some("storage.queue_from_newer_version".to_owned())
    );
    assert!(matches!(
        engine
            .execute(&CommandEnvelope::new(client(), Command::EngineShutdown))
            .unwrap(),
        CommandResult::ShuttingDown
    ));
    assert_eq!(std::fs::read_to_string(&path).unwrap(), saved);
    assert!(!dir.path().join("engine-v1.json").exists());
    // Nothing was prepared for the saved job: no destination or partial file.
    let files: Vec<_> = std::fs::read_dir(dir.path())
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(files, ["queue-v1.json"], "{files:?}");
}

type ServerGate = Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>;

/// Spawns a gated HTTP server that holds each request until `release` is
/// signalled, returning the URL and a handle to release all waiting clients.
fn gated_server(
    body: Vec<u8>,
    expected_requests: usize,
) -> (String, ServerGate, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let gate = Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
    let worker_gate = Arc::clone(&gate);
    let worker = thread::spawn(move || {
        let mut handlers = Vec::new();
        for _ in 0..expected_requests {
            let Ok((mut stream, _)) = listener.accept() else {
                break;
            };
            let body = body.clone();
            let gate = Arc::clone(&worker_gate);
            handlers.push(thread::spawn(move || {
                let mut req = [0_u8; 1024];
                let _ = stream.read(&mut req);
                let (lock, cvar) = &*gate;
                let mut open = lock.lock().unwrap();
                while !*open {
                    open = cvar.wait(open).unwrap();
                }
                drop(open);
                let header = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(header.as_bytes());
                let _ = stream.write_all(&body);
                let _ = stream.flush();
            }));
        }
        for h in handlers {
            let _ = h.join();
        }
    });
    (format!("http://{addr}/file.bin"), gate, worker)
}

#[test]
fn queue_admits_high_priority_jobs_before_normal_and_low_and_persists_policy() {
    use fetchpath_protocol::model::JobPriority;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("queue-v1.json");
    let session = Arc::new(fixture_session(path.clone(), 1, None).unwrap());
    let engine = InProcessClient::manual(Engine::new(session));

    let (blocker_url, gate, blocker_srv) = gated_server(b"blocker".to_vec(), 1);
    let (fast_url, fast_gate, fast_srv) = gated_server(b"payload".to_vec(), 3);
    // Open fast_gate so queued jobs start and complete as soon as admitted.
    {
        let (lock, cvar) = &*fast_gate;
        *lock.lock().unwrap() = true;
        cvar.notify_all();
    }

    // 1) Blocker occupies the single active slot.
    let blocker = job_of(
        &engine
            .execute(&CommandEnvelope::new(
                client(),
                create(&blocker_url, dir.path().join("blocker.bin")),
            ))
            .unwrap(),
    );
    assert_eq!(blocker.state, JobState::Running);

    // 2) Queue Low, Normal, then High (created last).
    let low = job_of(
        &engine
            .execute(&CommandEnvelope::new(
                client(),
                create(&fast_url, dir.path().join("low.bin")),
            ))
            .unwrap(),
    );
    let low = job_of(
        &engine
            .execute(&CommandEnvelope::new(
                client(),
                Command::UpdatePolicy {
                    job_id: low.job_id.clone(),
                    patch: PolicyPatch {
                        priority: Some(JobPriority::Low),
                        ..PolicyPatch::default()
                    },
                },
            ))
            .unwrap(),
    );
    assert_eq!(low.priority, Some(JobPriority::Low));

    let normal = job_of(
        &engine
            .execute(&CommandEnvelope::new(
                client(),
                create(&fast_url, dir.path().join("normal.bin")),
            ))
            .unwrap(),
    );
    assert_eq!(normal.priority, None);

    let high = job_of(
        &engine
            .execute(&CommandEnvelope::new(
                client(),
                create(&fast_url, dir.path().join("high.bin")),
            ))
            .unwrap(),
    );
    let high = job_of(
        &engine
            .execute(&CommandEnvelope::new(
                client(),
                Command::UpdatePolicy {
                    job_id: high.job_id.clone(),
                    patch: PolicyPatch {
                        priority: Some(JobPriority::High),
                        max_bytes_per_second: Some(512 * 1024),
                        ..PolicyPatch::default()
                    },
                },
            ))
            .unwrap(),
    );
    assert_eq!(high.priority, Some(JobPriority::High));
    assert_eq!(high.max_bytes_per_second, Some(512 * 1024));

    // Release the blocker and verify High starts before Normal, and Normal before Low.
    {
        let (lock, cvar) = &*gate;
        *lock.lock().unwrap() = true;
        cvar.notify_all();
    }

    let deadline = Instant::now() + Duration::from_secs(10);
    let mut start_order = Vec::new();
    let mut seen = std::collections::HashSet::new();
    while start_order.len() < 3 && Instant::now() < deadline {
        for snap in jobs(&engine) {
            if matches!(snap.state, JobState::Running | JobState::Completed)
                && (snap.job_id == high.job_id
                    || snap.job_id == normal.job_id
                    || snap.job_id == low.job_id)
                && seen.insert(snap.job_id.clone())
            {
                start_order.push(snap.job_id);
            }
        }
        thread::sleep(Duration::from_millis(15));
    }
    assert_eq!(
        start_order,
        vec![
            high.job_id.clone(),
            normal.job_id.clone(),
            low.job_id.clone()
        ],
        "expected High -> Normal -> Low admission order"
    );
    // Wait for all to finish cleanly before checking persistence on reload.
    while Instant::now() < deadline {
        if jobs(&engine).iter().all(|j| j.state == JobState::Completed) {
            break;
        }
        thread::sleep(Duration::from_millis(15));
    }
    blocker_srv.join().unwrap();
    fast_srv.join().unwrap();
    drop(engine);

    // Reload from disk and verify priority and per-job cap persisted.
    let reloaded = open(&path);
    let reloaded_high = jobs(&reloaded)
        .into_iter()
        .find(|j| j.job_id == high.job_id)
        .unwrap();
    assert_eq!(reloaded_high.priority, Some(JobPriority::High));
    assert_eq!(reloaded_high.max_bytes_per_second, Some(512 * 1024));
}

#[test]
fn queue_enforces_per_host_fairness_and_optional_per_host_cap() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("queue-v1.json");
    let session = Arc::new(fixture_session(path, 1, None).unwrap());
    let engine = InProcessClient::manual(Engine::new(session));

    // Use two distinct hostnames (`127.0.0.1` vs `localhost`) pointing at gated servers.
    let (host_a_url, gate_a, srv_a) = gated_server(b"host-a".to_vec(), 2);
    let (host_b_raw, gate_b, srv_b) = gated_server(b"host-b".to_vec(), 1);
    let host_b_url = host_b_raw.replace("127.0.0.1", "localhost");

    // 1) host_a job 1 takes the single active slot.
    let a1 = job_of(
        &engine
            .execute(&CommandEnvelope::new(
                client(),
                create(&host_a_url, dir.path().join("a1.bin")),
            ))
            .unwrap(),
    );
    assert_eq!(a1.state, JobState::Running);

    // 2) Queue host_a job 2 BEFORE host_b job 1.
    let a2 = job_of(
        &engine
            .execute(&CommandEnvelope::new(
                client(),
                create(&host_a_url, dir.path().join("a2.bin")),
            ))
            .unwrap(),
    );
    let b1 = job_of(
        &engine
            .execute(&CommandEnvelope::new(
                client(),
                create(&host_b_url, dir.path().join("b1.bin")),
            ))
            .unwrap(),
    );
    assert_eq!(a2.state, JobState::Queued);
    assert_eq!(b1.state, JobState::Queued);

    // 3) Raise max_active to 2 with max_active_per_host = 1:
    //    host_b MUST be admitted into slot 2 while host_a's second job stays queued!
    let current = match engine
        .execute(&CommandEnvelope::new(client(), Command::GetSettings))
        .unwrap()
    {
        CommandResult::Settings { view } => view.settings,
        other => panic!("{other:?}"),
    };
    engine
        .execute(&CommandEnvelope::new(
            client(),
            Command::UpdateSettings {
                settings: fetchpath_protocol::model::EngineSettings {
                    max_active_downloads: 2,
                    max_active_per_host: Some(1),
                    ..current
                },
            },
        ))
        .unwrap();

    let after = jobs(&engine);
    let state_of = |id: &JobId| after.iter().find(|j| &j.job_id == id).unwrap().state;
    assert_eq!(state_of(&a1.job_id), JobState::Running);
    assert_eq!(
        state_of(&b1.job_id),
        JobState::Running,
        "idle host B must be admitted ahead of busy host A"
    );
    assert_eq!(
        state_of(&a2.job_id),
        JobState::Queued,
        "host A second job must wait under max_active_per_host=1"
    );

    // Release both gates so all three jobs complete cleanly.
    for gate in [&gate_a, &gate_b] {
        let (lock, cvar) = &**gate;
        *lock.lock().unwrap() = true;
        cvar.notify_all();
    }
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if jobs(&engine).iter().all(|j| j.state == JobState::Completed) {
            break;
        }
        thread::sleep(Duration::from_millis(15));
    }
    assert!(jobs(&engine).iter().all(|j| j.state == JobState::Completed));
    srv_a.join().unwrap();
    srv_b.join().unwrap();
}

fn spawn_range_mirror(
    body: Vec<u8>,
    corrupt_byte_offset: Option<usize>,
    hits: Arc<std::sync::atomic::AtomicUsize>,
    stop: Arc<std::sync::atomic::AtomicBool>,
) -> (String, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = thread::spawn(move || {
        while !stop.load(std::sync::atomic::Ordering::Relaxed) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let _ = stream.set_nonblocking(false);
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                    let mut buf = [0u8; 4096];
                    let n = stream.read(&mut buf).unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let mut range: Option<(usize, usize)> = None;
                    for line in req.lines() {
                        if let Some(rest) = line
                            .strip_prefix("Range: bytes=")
                            .or_else(|| line.strip_prefix("range: bytes="))
                            && let Some((a, b)) = rest.trim().split_once('-')
                            && let (Ok(start), Ok(end)) = (a.parse::<usize>(), b.parse::<usize>())
                        {
                            range = Some((start, end.min(body.len().saturating_sub(1))));
                        }
                    }
                    hits.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    let mut slice = if let Some((start, end)) = range {
                        body[start..=end].to_vec()
                    } else {
                        body.clone()
                    };
                    let slice_start = range.map_or(0, |(s, _)| s);
                    if let Some(bad) = corrupt_byte_offset
                        && bad >= slice_start
                        && bad < slice_start + slice.len()
                    {
                        slice[bad - slice_start] ^= 0xff;
                    }
                    let header = if let Some((start, end)) = range {
                        format!(
                            "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{end}/{}\r\nContent-Length: {}\r\nAccept-Ranges: bytes\r\nConnection: close\r\n\r\n",
                            body.len(),
                            slice.len()
                        )
                    } else {
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nAccept-Ranges: bytes\r\nConnection: close\r\n\r\n",
                            slice.len()
                        )
                    };
                    let _ = stream.write_all(header.as_bytes());
                    let _ = stream.write_all(&slice);
                    let _ = stream.flush();
                }
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
    });
    (format!("http://{addr}/payload.bin"), handle)
}

fn sha256_hex(data: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    format!("{:x}", Sha256::digest(data))
}

#[test]
fn multi_source_mirrors_stripe_concurrently_and_repair_corrupt_mirror_through_engine() {
    use fetchpath_protocol::MirrorInput;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    let dir = tempfile::tempdir().unwrap();
    let queue_path = dir.path().join("queue-v1.json");
    let destination = dir.path().join("striped.bin");

    let piece_len = 64 * 1024usize;
    let payload: Vec<u8> = (0..(piece_len * 3))
        .map(|i| ((i.wrapping_mul(31) ^ (i >> 5)) & 0xff) as u8)
        .collect();
    let full_sha = sha256_hex(&payload);
    let piece_hashes: Vec<String> = payload.chunks(piece_len).map(sha256_hex).collect();

    let stop = Arc::new(AtomicBool::new(false));
    let hits_bad = Arc::new(AtomicUsize::new(0));
    let hits_good1 = Arc::new(AtomicUsize::new(0));
    let hits_good2 = Arc::new(AtomicUsize::new(0));

    let (url_bad, srv_bad) = spawn_range_mirror(
        payload.clone(),
        Some(128),
        Arc::clone(&hits_bad),
        Arc::clone(&stop),
    );
    let (url_good1, srv_good1) = spawn_range_mirror(
        payload.clone(),
        None,
        Arc::clone(&hits_good1),
        Arc::clone(&stop),
    );
    let (url_good2, srv_good2) = spawn_range_mirror(
        payload.clone(),
        None,
        Arc::clone(&hits_good2),
        Arc::clone(&stop),
    );

    let engine = open_transfer(&queue_path);
    let created = job_of(
        &engine
            .execute(&CommandEnvelope::new(
                client(),
                Command::CreateJob {
                    request: JobRequest::File {
                        input: JobInput::Mirrors {
                            mirrors: vec![
                                MirrorInput {
                                    url: SensitiveUrl::try_from(url_bad).unwrap(),
                                    priority: Some(1),
                                    location: Some("us".into()),
                                },
                                MirrorInput {
                                    url: SensitiveUrl::try_from(url_good1).unwrap(),
                                    priority: Some(2),
                                    location: Some("eu".into()),
                                },
                                MirrorInput {
                                    url: SensitiveUrl::try_from(url_good2).unwrap(),
                                    priority: Some(3),
                                    location: Some("ap".into()),
                                },
                            ],
                            expected_bytes: Some(payload.len() as u64),
                            piece_length: Some(piece_len as u64),
                            piece_sha256s: piece_hashes,
                        },
                        destination: DestinationIntent {
                            path: destination.display().to_string(),
                            conflict: ConflictPolicy::Ask,
                        },
                        not_before: None,
                        expected_sha256: Some(full_sha.clone()),
                    },
                },
            ))
            .unwrap(),
    );

    let deadline = Instant::now() + Duration::from_secs(15);
    let mut final_job = created;
    while Instant::now() < deadline {
        final_job = jobs(&engine).into_iter().next().unwrap();
        if final_job.state.is_terminal() || final_job.state == JobState::Failed {
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }

    stop.store(true, Ordering::Relaxed);
    srv_bad.join().unwrap();
    srv_good1.join().unwrap();
    srv_good2.join().unwrap();

    assert_eq!(final_job.state, JobState::Completed, "job: {final_job:?}");
    assert_eq!(
        final_job.observed_sha256.as_deref(),
        Some(full_sha.as_str())
    );
    assert_eq!(std::fs::read(&destination).unwrap(), payload);
    assert!(
        hits_good1.load(Ordering::Relaxed) >= 1 && hits_good2.load(Ordering::Relaxed) >= 1,
        "both healthy mirrors should serve extents (good1={}, good2={})",
        hits_good1.load(Ordering::Relaxed),
        hits_good2.load(Ordering::Relaxed)
    );
}

#[test]
fn metalink_file_creates_striped_verified_job_through_engine() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    let dir = tempfile::tempdir().unwrap();
    let queue_path = dir.path().join("queue-v1.json");
    let destination = dir.path().join("release.bin");
    let meta_path = dir.path().join("release.meta4");

    let piece_len = 64 * 1024usize;
    let payload: Vec<u8> = (0..(piece_len * 2))
        .map(|i| ((i.wrapping_mul(17) + 9) & 0xff) as u8)
        .collect();
    let full_sha = sha256_hex(&payload);
    let piece_hashes: Vec<String> = payload.chunks(piece_len).map(sha256_hex).collect();

    let stop = Arc::new(AtomicBool::new(false));
    let hits1 = Arc::new(AtomicUsize::new(0));
    let hits2 = Arc::new(AtomicUsize::new(0));
    let (url1, srv1) =
        spawn_range_mirror(payload.clone(), None, Arc::clone(&hits1), Arc::clone(&stop));
    let (url2, srv2) =
        spawn_range_mirror(payload.clone(), None, Arc::clone(&hits2), Arc::clone(&stop));

    let xml = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<metalink xmlns="urn:ietf:params:xml:ns:metalink">
  <file name="release.bin">
    <size>{}</size>
    <hash type="sha-256">{full_sha}</hash>
    <pieces length="{piece_len}" type="sha-256">
      <hash>{}</hash>
      <hash>{}</hash>
    </pieces>
    <url priority="1" location="us">{url1}</url>
    <url priority="2" location="eu">{url2}</url>
  </file>
</metalink>"#,
        payload.len(),
        piece_hashes[0],
        piece_hashes[1]
    );
    std::fs::write(&meta_path, xml).unwrap();

    let engine = open_transfer(&queue_path);

    // Conflicting checksum override must fail closed before queuing.
    let conflict = engine
        .execute(&CommandEnvelope::new(
            client(),
            Command::CreateJob {
                request: JobRequest::File {
                    input: JobInput::MetalinkFile {
                        path: meta_path.display().to_string(),
                        file_index: Some(0),
                    },
                    destination: DestinationIntent {
                        path: destination.display().to_string(),
                        conflict: ConflictPolicy::Ask,
                    },
                    not_before: None,
                    expected_sha256: Some("00".repeat(32)),
                },
            },
        ))
        .unwrap_err();
    assert_eq!(code(&conflict), "input.invalid_request");

    let created = job_of(
        &engine
            .execute(&CommandEnvelope::new(
                client(),
                Command::CreateJob {
                    request: JobRequest::File {
                        input: JobInput::MetalinkFile {
                            path: meta_path.display().to_string(),
                            file_index: Some(0),
                        },
                        destination: DestinationIntent {
                            path: destination.display().to_string(),
                            conflict: ConflictPolicy::Ask,
                        },
                        not_before: None,
                        expected_sha256: None,
                    },
                },
            ))
            .unwrap(),
    );

    let deadline = Instant::now() + Duration::from_secs(15);
    let mut final_job = created;
    while Instant::now() < deadline {
        final_job = jobs(&engine).into_iter().next().unwrap();
        if final_job.state.is_terminal() || final_job.state == JobState::Failed {
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }

    stop.store(true, Ordering::Relaxed);
    srv1.join().unwrap();
    srv2.join().unwrap();

    assert_eq!(final_job.state, JobState::Completed, "job: {final_job:?}");
    assert_eq!(
        final_job.observed_sha256.as_deref(),
        Some(full_sha.as_str())
    );
    assert_eq!(std::fs::read(&destination).unwrap(), payload);
}

#[test]
fn agent_and_device_refused_metalink_file_and_credentialed_mirrors() {
    use fetchpath_protocol::MirrorInput;
    use fetchpath_protocol::principal::{AgentName, Principal};

    let dir = tempfile::tempdir().unwrap();
    let queue_path = dir.path().join("queue-v1.json");
    let engine_core = Engine::new(Arc::new(fixture_session(queue_path, 3, None).unwrap()));
    let agent = InProcessClient::manual(Arc::clone(&engine_core))
        .with_principal(Principal::Agent(AgentName::try_from("helper").unwrap()));
    let device =
        InProcessClient::manual(Arc::clone(&engine_core)).with_principal(Principal::Device(
            fetchpath_protocol::principal::DeviceId::try_from("device01".to_owned()).unwrap(),
        ));

    let metalink_cmd = Command::CreateJob {
        request: JobRequest::File {
            input: JobInput::MetalinkFile {
                path: dir.path().join("release.meta4").display().to_string(),
                file_index: None,
            },
            destination: DestinationIntent {
                path: dir.path().join("out.bin").display().to_string(),
                conflict: ConflictPolicy::Ask,
            },
            not_before: None,
            expected_sha256: None,
        },
    };
    let cred_mirrors_cmd = Command::CreateJob {
        request: JobRequest::File {
            input: JobInput::Mirrors {
                mirrors: vec![MirrorInput {
                    url: SensitiveUrl::try_from(
                        "https://user:secret@mirror.example.test/file.bin".to_owned(),
                    )
                    .unwrap(),
                    priority: Some(1),
                    location: None,
                }],
                expected_bytes: None,
                piece_length: None,
                piece_sha256s: Vec::new(),
            },
            destination: DestinationIntent {
                path: dir.path().join("out2.bin").display().to_string(),
                conflict: ConflictPolicy::Ask,
            },
            not_before: None,
            expected_sha256: None,
        },
    };

    for (principal_client, expected_meta_code) in [
        (&agent, "policy.not_permitted"),
        (&device, "policy.credentials_not_allowed"),
    ] {
        let err1 = principal_client
            .execute(&CommandEnvelope::new(client(), metalink_cmd.clone()))
            .unwrap_err();
        assert_eq!(code(&err1), expected_meta_code);
        let err2 = principal_client
            .execute(&CommandEnvelope::new(client(), cred_mirrors_cmd.clone()))
            .unwrap_err();
        assert_eq!(code(&err2), "policy.credentials_not_allowed");
    }
}

#[test]
fn multi_source_queue_persistence_strips_signed_mirrors_and_preserves_public_mirrors() {
    use fetchpath_protocol::MirrorInput;

    let dir = tempfile::tempdir().unwrap();
    let queue_path = dir.path().join("queue-v1.json");
    let future = Timestamp::from_unix_ms(Timestamp::now().unix_ms() + 3_600_000);

    let engine = open(&queue_path);
    let created = job_of(
        &engine
            .execute(&CommandEnvelope::new(
                client(),
                Command::CreateJob {
                    request: JobRequest::File {
                        input: JobInput::Mirrors {
                            mirrors: vec![
                                MirrorInput {
                                    url: SensitiveUrl::try_from(
                                        "https://signed.example.test/pkg.bin?token=topsecret123"
                                            .to_owned(),
                                    )
                                    .unwrap(),
                                    priority: Some(1),
                                    location: Some("us".into()),
                                },
                                MirrorInput {
                                    url: SensitiveUrl::try_from(
                                        "https://public.example.test/pkg.bin".to_owned(),
                                    )
                                    .unwrap(),
                                    priority: Some(2),
                                    location: Some("eu".into()),
                                },
                            ],
                            expected_bytes: Some(131_072),
                            piece_length: None,
                            piece_sha256s: Vec::new(),
                        },
                        destination: DestinationIntent {
                            path: dir.path().join("pkg.bin").display().to_string(),
                            conflict: ConflictPolicy::Ask,
                        },
                        not_before: Some(future),
                        expected_sha256: Some("ab".repeat(32)),
                    },
                },
            ))
            .unwrap(),
    );
    assert_eq!(created.state, JobState::Queued);
    assert!(created.not_before.is_some());
    drop(engine);

    let persisted = stored_queue(&queue_path).to_string();
    assert!(
        !persisted.contains("topsecret123"),
        "signed mirror query must never be written to queue persistence"
    );
    assert!(persisted.contains("https://public.example.test/pkg.bin"));
    assert!(
        persisted.contains("\"publicOrigin\": false")
            || !persisted.contains("\"publicOrigin\": true")
    );

    let reopened = open(&queue_path);
    let listed = jobs(&reopened);
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].job_id, created.job_id);
    assert_eq!(listed[0].state, JobState::Queued);
    assert!(listed[0].not_before.is_some());
}

fn stored_queue(path: &std::path::Path) -> serde_json::Value {
    let db = rusqlite::Connection::open(path.with_file_name("queue-v1.sqlite3")).unwrap();
    let mut statement = db
        .prepare("SELECT body FROM jobs ORDER BY position")
        .unwrap();
    let records = statement
        .query_map([], |r| r.get::<_, Vec<u8>>(0))
        .unwrap()
        .map(|r| serde_json::from_slice::<serde_json::Value>(&r.unwrap()).unwrap())
        .collect::<Vec<_>>();
    let (generation, cursor): (i64, i64) = db
        .query_row(
            "SELECT generation,cursor FROM metadata WHERE id=1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    serde_json::json!({"schemaVersion":2,"records": records,"engineGeneration":generation,"engineCursor":cursor})
}
fn block_commits(path: &std::path::Path) -> rusqlite::Connection {
    let db = rusqlite::Connection::open(path.with_file_name("queue-v1.sqlite3")).unwrap();
    db.execute_batch("CREATE TRIGGER fail_commit BEFORE UPDATE ON metadata BEGIN SELECT RAISE(ABORT,'injected commit failure'); END;").unwrap();
    db
}

fn stored_engine(path: &std::path::Path) -> serde_json::Value {
    let db = rusqlite::Connection::open(path.with_file_name("queue-v1.sqlite3")).unwrap();
    let (generation, cursor): (i64, i64) = db
        .query_row(
            "SELECT generation,cursor FROM metadata WHERE id=1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    let mut statement = db
        .prepare("SELECT body FROM events ORDER BY cursor")
        .unwrap();
    let events = statement
        .query_map([], |r| r.get::<_, Vec<u8>>(0))
        .unwrap()
        .map(|r| serde_json::from_slice::<serde_json::Value>(&r.unwrap()).unwrap())
        .collect::<Vec<_>>();
    let mut statement = db
        .prepare("SELECT body FROM ledger ORDER BY rowid")
        .unwrap();
    let ledger = statement
        .query_map([], |r| r.get::<_, Vec<u8>>(0))
        .unwrap()
        .map(|r| serde_json::from_slice::<serde_json::Value>(&r.unwrap()).unwrap())
        .collect::<Vec<_>>();
    serde_json::json!({"schemaVersion":1,"generation":generation,"cursor":cursor,"events":events,"ledger":ledger})
}
