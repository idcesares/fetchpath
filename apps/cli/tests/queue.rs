//! The queue commands (FP-058), run as separate processes against a real
//! engine over the pipe, each test in its own data folder: exit codes,
//! `--json` shapes, and job references by queue index or id prefix.
#![cfg(windows)]

mod common;

use common::*;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

#[test]
fn download_keeps_its_exit_codes_and_joins_the_shared_queue() {
    let home = Home::new();
    let base = server(body(40_000), Duration::from_millis(1));
    let link = format!("{base}/file.bin");

    // Saved, into Downloads without a destination; the JSON record keeps
    // its shape.
    let (exit, lines) = home.json(&["download", &link, "--json"]);
    assert_eq!(exit, 0);
    let saved = &lines[0];
    assert_eq!(saved["result"], "downloaded_observed");
    assert_eq!(saved["bytes"], 40_000);
    assert_eq!(saved["checksum_matched"], false);
    let destination = home
        .dir
        .path()
        .join("profile")
        .join("Downloads")
        .join("file.bin");
    assert_eq!(saved["destination"], destination.display().to_string());
    assert_eq!(std::fs::read(&destination).unwrap(), body(40_000));
    let observed = saved["observed_sha256"].as_str().unwrap().to_owned();

    // A relative destination is taken from the folder the command ran in;
    // --quiet prints only the path.
    let quiet = home.run(&["download", &link, "copy.bin", "--quiet"]);
    assert_eq!(code(&quiet), 0, "{}", text(&quiet.stderr));
    assert_eq!(
        text(&quiet.stdout).trim(),
        home.out().join("copy.bin").display().to_string()
    );
    assert!(quiet.stderr.is_empty());

    // 3: never overwritten.
    let conflict = home.run(&["download", &link, "copy.bin"]);
    assert_eq!(code(&conflict), 3, "{}", text(&conflict.stderr));

    // 4: the server refused.
    let (exit, lines) = home.json(&["download", &format!("{base}/missing.bin"), "--json"]);
    assert_eq!(exit, 4);
    assert_eq!(lines[0]["result"], "failed");
    assert_eq!(lines[0]["error_code"], "source.transfer_failed");

    // 5: a checksum that does not match saves nothing.
    let wrong = "0".repeat(64);
    let mismatch = home.run(&["download", &link, "checked.bin", "--sha256", &wrong]);
    assert_eq!(code(&mismatch), 5, "{}", text(&mismatch.stderr));
    assert!(!home.out().join("checked.bin").exists());
    // ... and one that does saves it.
    let matched = home.run(&["download", &link, "checked.bin", "--sha256", &observed]);
    assert_eq!(code(&matched), 0, "{}", text(&matched.stderr));
    assert!(text(&matched.stderr).contains("matches the checksum you entered"));

    // 2: bad input, refused before anything is queued.
    assert_eq!(code(&home.run(&["download", &link, "--sha256", "12"])), 2);
    assert_eq!(code(&home.run(&["download"])), 2);
    assert_eq!(code(&home.run(&["download", "ftp:/nope", "x.bin"])), 2);

    // 6: the folder cannot be written. Automatic retries are turned off so
    // the first failure is the last.
    assert_eq!(code(&home.run(&["settings", "auto-retry", "off"])), 0);
    std::fs::write(home.out().join("afile"), b"x").unwrap();
    let unwritable = home.run(&["download", &link, "afile/inside.bin"]);
    assert_eq!(code(&unwritable), 6, "{}", text(&unwritable.stderr));

    // Every download is in the shared queue and its history.
    let jobs = home.jobs();
    assert_eq!(jobs.len(), 7, "{jobs:?}");
    assert!(jobs.iter().all(|job| job["job_id"].is_string()));
    let (exit, lines) = home.json(&["history", "checked", "--json"]);
    assert_eq!(exit, 0);
    assert_eq!(lines[0]["type"], "Jobs");
    let states: Vec<&str> = lines[0]["jobs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|job| job["state"].as_str().unwrap())
        .collect();
    assert_eq!(states, ["completed", "failed"]);
}

#[test]
fn a_download_cancelled_from_another_client_exits_130() {
    let home = Home::new();
    // Keep publication impossible until both clients have observed cancellation,
    // regardless of process startup delays or parallel transfer speed.
    let (base, _gate) = held_server(body(2_000_000));
    let mut download = home
        .command(&["download", &format!("{base}/slow.bin"), "--json"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    home.wait_for_state(0, "running");
    // Someone else following the same job sees it end cancelled too.
    let mut watch = home
        .command(&["watch", "1"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    thread::sleep(Duration::from_millis(500));
    let cancel = home.run(&["cancel", "1"]);
    assert_eq!(code(&cancel), 0, "{}", text(&cancel.stderr));

    let deadline = Instant::now() + Duration::from_secs(20);
    let status = loop {
        if let Some(status) = download.try_wait().unwrap() {
            break status;
        }
        assert!(Instant::now() < deadline, "download kept waiting");
        thread::sleep(Duration::from_millis(50));
    };
    assert_eq!(status.code(), Some(130));
    let deadline = Instant::now() + Duration::from_secs(20);
    let watched = loop {
        if let Some(status) = watch.try_wait().unwrap() {
            break status;
        }
        assert!(Instant::now() < deadline, "watch kept waiting");
        thread::sleep(Duration::from_millis(50));
    };
    assert_eq!(watched.code(), Some(130));
    let mut stdout = String::new();
    download
        .stdout
        .take()
        .unwrap()
        .read_to_string(&mut stdout)
        .unwrap();
    let result: Value = serde_json::from_str(stdout.trim()).unwrap();
    assert_eq!(result["result"], "cancelled");
    assert!(!home.out().join("slow.bin").exists());
}

#[test]
fn queue_commands_control_jobs_by_index_and_id_prefix() {
    let home = Home::new();
    let (base, gate) = held_server(body(3_000_000));

    // A scheduled job, then a running one: the newest is number 1.
    let (exit, lines) = home.json(&["add", &format!("{base}/later.bin"), "--at", "+1h", "--json"]);
    assert_eq!(exit, 0);
    assert_eq!(lines[0]["type"], "Job");
    assert_eq!(lines[0]["job"]["state"], "queued");
    assert!(lines[0]["job"]["not_before"].is_string());
    let later = lines[0]["job"]["job_id"].as_str().unwrap().to_owned();

    let (exit, lines) = home.json(&["add", &format!("{base}/now.bin"), "--to", "./", "--json"]);
    assert_eq!(exit, 0);
    let now = lines[0]["job"]["job_id"].as_str().unwrap().to_owned();
    assert_eq!(
        lines[0]["job"]["destination"],
        home.out().join("now.bin").display().to_string()
    );
    assert_eq!(home.jobs()[0]["job_id"], now.as_str());
    home.wait_for_state(0, "running");

    // Pause by index, resume by id prefix.
    let (exit, lines) = home.json(&["pause", "1", "--json"]);
    assert_eq!(exit, 0);
    assert_eq!(lines[0]["type"], "Control");
    assert_eq!(lines[0]["outcome"], "accepted");
    home.wait_for_state(0, "paused");
    let (exit, lines) = home.json(&["show", &now[..6], "--json"]);
    assert_eq!(exit, 0);
    assert_eq!(lines[0]["job"]["state"], "paused");
    let (exit, lines) = home.json(&["resume", &now[..6], "--json"]);
    assert_eq!(exit, 0, "{lines:?}");
    assert_eq!(lines[0]["type"], "Job");

    // watch follows it to the end as protocol messages.
    let mut watch = home
        .command(&["watch", &now[..8], "--json"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut reader = BufReader::new(watch.stdout.take().unwrap());
    let mut first = String::new();
    reader.read_line(&mut first).unwrap();
    // Subscribe before permitting completion, so event assertions do not
    // depend on a transfer being slower than CLI process startup.
    drop(gate);
    let mut rest = String::new();
    reader.read_to_string(&mut rest).unwrap();
    let watched = watch.wait_with_output().unwrap();
    assert_eq!(code(&watched), 0, "{}", text(&watched.stderr));
    let lines: Vec<Value> = first
        .lines()
        .chain(rest.lines())
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert!(matches!(
        lines[0]["type"].as_str(),
        Some("Subscribed" | "SnapshotBoundary")
    ));
    assert!(
        lines[1..]
            .iter()
            .all(|line| matches!(line["message"].as_str(), Some("event" | "progress")))
    );
    assert!(
        lines.iter().any(|line| line["kind"] == "state_changed"
            && line["public_payload"]["state"] == "completed"),
        "{lines:?}"
    );
    assert_eq!(
        std::fs::read(home.out().join("now.bin")).unwrap(),
        body(3_000_000)
    );

    // Cancel the scheduled one by prefix, then remove both.
    let (exit, lines) = home.json(&["cancel", &later[..5], "--json"]);
    assert_eq!(exit, 0);
    assert_eq!(lines[0]["outcome"], "accepted");
    home.wait_for_state(1, "cancelled");
    let (exit, lines) = home.json(&["rm", "1", "2", "--json"]);
    assert_eq!(exit, 0);
    assert_eq!(lines.len(), 2);
    assert!(lines.iter().all(|line| line["type"] == "Removed"));
    assert!(home.jobs().is_empty());

    // A failed download can be retried; references that match nothing are
    // bad input.
    let failed = home.run(&["add", &format!("{base}/missing.bin"), "--wait"]);
    assert_eq!(code(&failed), 4, "{}", text(&failed.stderr));
    let (exit, lines) = home.json(&["retry", "1", "--json"]);
    assert_eq!(exit, 0, "{lines:?}");
    assert_eq!(lines[0]["type"], "Job");
    let (exit, lines) = home.json(&["show", "7", "--json"]);
    assert_eq!(exit, 2);
    assert_eq!(lines[0]["error"]["code"], "input.invalid_request");
    assert_eq!(code(&home.run(&["pause", "zzzzz"])), 2);
    assert_eq!(code(&home.run(&["pause"])), 2);
}

#[test]
fn add_wait_batch_settings_inspect_and_engine_status() {
    let home = Home::new();
    let base = server(body(50_000), Duration::from_millis(1));

    // add --wait ends like download: saved, or the checksum's exit code.
    let saved = home.run(&["add", &format!("{base}/a.bin"), "--to", "a.bin", "--wait"]);
    assert_eq!(code(&saved), 0, "{}", text(&saved.stderr));
    assert!(text(&saved.stdout).contains(&home.out().join("a.bin").display().to_string()));
    let wrong = "f".repeat(64);
    let mismatch = home.run(&[
        "add",
        &format!("{base}/b.bin"),
        "--to",
        "b.bin",
        "--sha256",
        &wrong,
        "--wait",
    ]);
    assert_eq!(code(&mismatch), 5, "{}", text(&mismatch.stderr));

    // Without --to, a job goes to Downloads.
    let (exit, lines) = home.json(&["add", &format!("{base}/c.bin"), "--json"]);
    assert_eq!(exit, 0);
    assert_eq!(
        lines[0]["job"]["destination"],
        home.dir
            .path()
            .join("profile")
            .join("Downloads")
            .join("c.bin")
            .display()
            .to_string()
    );

    // A batch file: a link with its own destination, a comment, a plain link.
    let list = home.out().join("links.txt");
    std::fs::write(
        &list,
        format!("{base}/d.bin d.bin\n# skipped\n\n{base}/e.bin\n"),
    )
    .unwrap();
    let batch = home.run(&["batch", "links.txt", "--to", "./", "--wait"]);
    assert_eq!(code(&batch), 0, "{}", text(&batch.stderr));
    assert!(home.out().join("d.bin").exists());
    assert!(home.out().join("e.bin").exists());
    assert_eq!(code(&home.run(&["batch", "nothing-here.txt"])), 2);

    // Settings: read one, change one (the engine's applied value comes
    // back), refuse an unknown name or a wrong type.
    let theme = home.run(&["settings", "theme"]);
    assert_eq!(text(&theme.stdout).trim(), "system");
    let (exit, lines) = home.json(&["settings", "max-active-downloads", "2", "--json"]);
    assert_eq!(exit, 0);
    assert_eq!(lines[0]["type"], "Settings");
    assert_eq!(lines[0]["view"]["settings"]["max_active_downloads"], 2);
    assert_eq!(code(&home.run(&["settings", "no-such-thing"])), 2);
    assert_eq!(code(&home.run(&["settings", "auto-retry", "maybe"])), 2);

    // inspect reports the engine's refusal as JSON and a nonzero exit.
    let (exit, lines) = home.json(&["inspect", &format!("{base}/page"), "--json"]);
    assert_ne!(exit, 0);
    assert!(lines[0]["error"]["code"].is_string());

    let (exit, lines) = home.json(&["engine", "status", "--json"]);
    assert_eq!(exit, 0);
    assert_eq!(lines[0]["type"], "EngineStatus");
    assert_eq!(lines[0]["status"]["schema_version"], 1);

    // Unknown options are bad input for every command.
    assert_eq!(code(&home.run(&["ls", "--bogus"])), 2);
    assert_eq!(code(&home.run(&["add", "--wait"])), 2);
}

#[test]
fn mirrors_and_a_selected_metalink_entry_download_through_the_queue() {
    let home = Home::new();
    let payload = body(20_000);
    let base = server(payload.clone(), Duration::ZERO);
    let hash = format!("{:x}", Sha256::digest(&payload));
    let bad = format!("{base}/missing.bin");
    let good = format!("{base}/healthy.bin");
    // The first mirror always returns 404. Completion proves the CLI sent
    // one multi-source job that could select the other URL.
    let output = home.run(&[
        "add",
        "--mirror",
        &bad,
        "--mirror",
        &good,
        "--sha256",
        &hash,
        "--to",
        "mirrored.bin",
        "--wait",
    ]);
    assert_eq!(code(&output), 0, "{}", text(&output.stderr));
    assert_eq!(home.jobs().len(), 1);
    assert_eq!(
        std::fs::read(home.out().join("mirrored.bin")).unwrap(),
        payload
    );

    std::fs::write(
        home.out().join("choices.meta4"),
        format!(
            r#"<metalink xmlns="urn:ietf:params:xml:ns:metalink">
        <file name="unselected.bin"><url>{bad}</url></file>
        <file name="selected.bin"><size>20000</size><url>{good}</url></file>
        </metalink>"#
        ),
    )
    .unwrap();
    let output = home.run(&[
        "add",
        "choices.meta4",
        "--file-index",
        "1",
        "--to",
        "./",
        "--wait",
    ]);
    assert_eq!(code(&output), 0, "{}", text(&output.stderr));
    assert_eq!(home.jobs().len(), 2);
    assert_eq!(
        std::fs::read(home.out().join("selected.bin")).unwrap(),
        payload
    );
    assert!(!home.out().join("unselected.bin").exists());
}

#[test]
fn rate_settings_and_running_job_policy_round_trip() {
    let home = Home::new();
    assert_eq!(
        home.json(&["settings", "max-bytes-per-second", "--json"]).1[0]["max_bytes_per_second"],
        0
    );
    for (field, input, key, applied) in [
        (
            "max-bytes-per-second",
            "2MB/s",
            "max_bytes_per_second",
            2_097_152,
        ),
        ("max-active-per-host", "2", "max_active_per_host", 2),
    ] {
        let (exit, lines) = home.json(&["settings", field, input, "--json"]);
        assert_eq!(exit, 0, "{lines:?}");
        assert_eq!(lines[0]["view"]["settings"][key], applied);
        assert_eq!(home.json(&["settings", field, "--json"]).1[0][key], applied);
        assert_eq!(code(&home.run(&["settings", field, "off"])), 0);
        assert_eq!(home.json(&["settings", field, "--json"]).1[0][key], 0);
    }
    let (base, _hold) = held_server(body(20_000));
    let (exit, lines) = home.json(&[
        "add",
        &format!("{base}/regular.bin"),
        "--priority",
        "high",
        "--limit-rate",
        "64KB/s",
        "--at",
        "+5m",
        "--json",
    ]);
    assert_eq!(exit, 0, "{lines:?}");
    assert_eq!(lines[0]["job"]["priority"], "high");
    assert_eq!(lines[0]["job"]["max_bytes_per_second"], 65_536);
    assert!(
        lines[0]["job"]["not_before"]
            .as_str()
            .is_some_and(|at| !at.starts_with("9999"))
    );
    let start = "2099-01-02T03:04:05Z";
    let (exit, lines) = home.json(&["policy", "1", "--at", start, "--json"]);
    assert_eq!(exit, 0, "{lines:?}");
    assert_eq!(lines[0]["job"]["not_before"], start);
    assert_eq!(home.jobs()[0]["not_before"], start);
    let conflicting = home.run(&["policy", "1", "--at", start, "--now"]);
    assert_eq!(code(&conflicting), 2);
    assert!(text(&conflicting.stderr).contains("use either --at or --now"));
    assert_eq!(home.jobs()[0]["not_before"], start);
    assert_eq!(code(&home.run(&["policy", "1", "--now"])), 0);
    home.wait_for_state(0, "running");
    let (exit, lines) = home.json(&[
        "policy",
        "1",
        "--priority",
        "low",
        "--limit-rate",
        "32768",
        "--json",
    ]);
    assert_eq!(exit, 0, "{lines:?}");
    assert_eq!(lines[0]["job"]["priority"], "low");
    assert_eq!(lines[0]["job"]["max_bytes_per_second"], 32_768);
    assert_eq!(home.jobs()[0]["priority"], "low");
    assert_eq!(home.jobs()[0]["max_bytes_per_second"], 32_768);
    let cleared = home.run(&["policy", "1", "--priority", "normal", "--limit-rate", "off"]);
    assert_eq!(code(&cleared), 0, "{}", text(&cleared.stderr));
    assert!(home.jobs()[0]["priority"].is_null());
    assert!(home.jobs()[0]["max_bytes_per_second"].is_null());
}

#[test]
fn add_with_priority_and_no_start_time_runs_immediately() {
    let home = Home::new();
    let (base, _hold) = held_server(body(20_000));
    let (exit, lines) = home.json(&[
        "add",
        &format!("{base}/priority.bin"),
        "--priority",
        "high",
        "--json",
    ]);
    assert_eq!(exit, 0, "{lines:?}");
    assert_eq!(lines[0]["job"]["priority"], "high");
    assert!(lines[0]["job"]["not_before"].is_null());
    assert_eq!(home.wait_for_state(0, "running")["priority"], "high");
}

#[test]
fn userinfo_and_secret_args_are_rejected_before_starting_the_engine() {
    let secret = "rejected-value-never-print";
    let injected = format!("ftp://alice:{secret}@localhost/file?foo=bar");
    let encoded = format!("ftp://al%69ce:{secret}%40@localhost/file");
    let slash = format!("ftp://alice:pa/{secret}@localhost/file");
    let query = format!("ftp://alice:pa?{secret}@localhost/file");
    let inline = format!("--password={secret}");
    let passphrase = format!("--passphrase={secret}");
    let inline_stdin = format!("--password-stdin={secret}");
    let short_password = format!("-p{secret}");
    let short_inline_password = format!("-p={secret}");
    let short_passphrase = format!("-P={secret}");
    let short_userinfo = format!("-ualice:{secret}");
    let short_unknown = format!("-界{secret}");
    let long_unknown = format!("--unknown={secret}");
    let link = "ftp://localhost/file";
    let temp = tempfile::tempdir().unwrap();
    let state = temp.path().join("untouched");
    for (args, expected) in [
        (vec!["add", &injected], "userinfo"),
        (vec!["add", &encoded], "userinfo"),
        (vec!["add", &slash], "userinfo"),
        (vec!["add", &query], "userinfo"),
        (vec![&injected], "userinfo"),
        (vec!["add", "--mirror", &injected], "userinfo"),
        (vec!["add", link, &inline], "hidden prompt"),
        (vec!["add", link, "--password", secret], "hidden prompt"),
        (vec!["add", link, &inline_stdin], "hidden prompt"),
        (vec!["add", link, "--passphrase", secret], "hidden prompt"),
        (vec!["add", link, &passphrase], "hidden prompt"),
        (vec!["add", link, &short_password], "hidden prompt"),
        (vec!["add", link, &short_inline_password], "hidden prompt"),
        (vec!["add", link, &short_passphrase], "hidden prompt"),
        (vec!["add", link, &short_userinfo], "hidden prompt"),
        (vec!["add", link, "-p", secret], "hidden prompt"),
        (vec!["add", link, &short_unknown], "unknown option -界"),
        (vec!["add", link, &long_unknown], "unknown option --unknown"),
        (vec!["download", link, &short_unknown], "unknown option -界"),
        (vec![&short_password], "unknown command -p"),
        (
            vec!["add", "sftp://localhost/file", "--username", "alice"],
            "--known-hosts",
        ),
        (
            vec!["add", "ftps://localhost/file", "--ca-bundle", secret],
            "--ca-bundle needs the path",
        ),
    ] {
        let result = Command::new(EXE)
            .args(args)
            .env("FETCHPATH_APP_DATA_DIR", &state)
            .output()
            .unwrap();
        assert_eq!(code(&result), 2);
        assert!(
            text(&result.stderr).contains(expected),
            "{}",
            text(&result.stderr)
        );
        assert!(!text(&result.stdout).contains(secret));
        assert!(!text(&result.stderr).contains(secret));
        assert!(!state.exists());
    }
}

#[test]
fn multi_link_add_identifies_each_failed_source() {
    let home = Home::new();
    let result = home.run(&["add", "first.meta4", "second.meta4"]);
    let stderr = text(&result.stderr);
    assert_eq!(code(&result), 2, "{stderr}");
    assert!(stderr.contains("fetchpath: first.meta4:"), "{stderr}");
    assert!(stderr.contains("fetchpath: second.meta4:"), "{stderr}");
}

#[test]
fn corrupt_queue_refuses_mutation_and_keeps_reads_available() {
    let home = Home::with_queue(Some(b"this is not a SQLite database"));
    let output = home.run(&["add", "http://127.0.0.1:9/no-transfer.bin", "--json"]);
    assert_eq!(code(&output), 6, "{}", text(&output.stderr));
    let json: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(json["error"]["code"], "storage.queue_corrupt");
    for (result, expected) in [
        (output, 6),
        (home.run(&["status"]), 0),
        (home.run(&["ls"]), 0),
        (home.run(&["clean"]), 6),
        (home.run(&["rm", "all"]), 6),
        (home.run(&["pause", "all"]), 6),
        (home.run(&["policy", "1", "--now"]), 6),
    ] {
        let error = text(&result.stderr);
        assert_eq!(code(&result), expected, "{error}");
        assert!(error.contains("read-only"), "{error}");
        assert!(
            error.contains("queue-v1.sqlite3 and queue-v1.sqlite3-wal"),
            "{error}"
        );
        assert!(error.contains("known-good backup"), "{error}");
    }
    assert_eq!(home.json(&["status", "--json"]).0, 0);
    assert_eq!(home.json(&["ls", "--json"]).0, 0);
    assert_eq!(
        code(&home.run(&["settings", "max-active-per-host", "2"])),
        6
    );
}

#[test]
fn ftp_password_from_stdin_is_used_without_appearing_in_cli_output_or_state() {
    let home = Home::new();
    let payload = b"FTP fixture data\n";
    let password = "cli-ftp-test-password-36a7";
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let link = format!("ftp://{}/payload.bin", listener.local_addr().unwrap());
    // One connection may be used to probe the size before another fetches
    // the file. Only the authenticated path serves bytes.
    thread::spawn(move || {
        for stream in listener.incoming().map_while(Result::ok) {
            thread::spawn(move || {
                let _ = handle_ftp_client(stream, payload, password);
            });
        }
    });
    let add = |options: &[&str]| {
        let mut child = home
            .command(&[
                "add",
                &link,
                "--username",
                "fixture",
                "--password-stdin",
                "--json",
            ])
            .args(options)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        writeln!(child.stdin.take().unwrap(), "{password}").unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(!text(&output.stdout).contains(password));
        assert!(!text(&output.stderr).contains(password));
        output
    };
    let output = add(&["--to", "ftp.bin", "--wait"]);
    assert_eq!(code(&output), 0, "{}", text(&output.stderr));
    assert!(
        text(&output.stderr).contains("plain FTP sends your password unencrypted"),
        "{}",
        text(&output.stderr)
    );
    assert_eq!(std::fs::read(home.out().join("ftp.bin")).unwrap(), payload);
    let state = home.dir.path().join("data");
    let secrets = state.join("compat-secrets");
    let stored = || std::fs::read_dir(&secrets).unwrap().count();
    let before = stored();
    let refused = add(&["--to", "refused.bin", "--sha256", "invalid"]);
    assert_eq!(code(&refused), 2, "{}", text(&refused.stdout));
    assert_eq!(
        stored(),
        before,
        "a rejected job left an unbound credential"
    );
    assert_secret_absent(&state, password.as_bytes());
}

// The plain FTP subset used by the session compatibility fixture.
fn handle_ftp_client(mut socket: TcpStream, payload: &[u8], password: &str) -> std::io::Result<()> {
    socket.set_read_timeout(Some(Duration::from_secs(5)))?;
    socket.write_all(b"220 Fetchpath FTP fixture ready\r\n")?;
    let mut reader = BufReader::new(socket.try_clone()?);
    let mut line = String::new();
    let mut known_user = false;
    let mut authed = false;
    let mut data = None;
    while reader.read_line(&mut line)? != 0 {
        let command = line.trim_end_matches(['\r', '\n']);
        let (verb, arg) = command.split_once(' ').unwrap_or((command, ""));
        let reply = match verb {
            "USER" => {
                known_user = arg == "fixture";
                "331 Password required\r\n".to_owned()
            }
            "PASS" if known_user && arg == password => {
                authed = true;
                "230 Logged in\r\n".to_owned()
            }
            _ if !authed => "530 Login incorrect\r\n".to_owned(),
            "PWD" => "257 \"/\" is current directory\r\n".to_owned(),
            "CWD" => "250 Directory changed\r\n".to_owned(),
            "TYPE" => "200 OK\r\n".to_owned(),
            "SIZE" => format!("213 {}\r\n", payload.len()),
            "EPSV" => {
                let passive = TcpListener::bind("127.0.0.1:0")?;
                let port = passive.local_addr()?.port();
                data = Some(passive);
                format!("229 Entering Extended Passive Mode (|||{port}|)\r\n")
            }
            "RETR" if data.is_some() => {
                socket.write_all(b"150 Opening binary data connection\r\n")?;
                {
                    let (mut stream, _) = data.take().unwrap().accept()?;
                    stream.write_all(payload)?;
                }
                "226 Transfer complete\r\n".to_owned()
            }
            "QUIT" => {
                socket.write_all(b"221 Goodbye\r\n")?;
                break;
            }
            _ => "502 Unsupported fixture command\r\n".to_owned(),
        };
        socket.write_all(reply.as_bytes())?;
        line.clear();
    }
    Ok(())
}

fn assert_secret_absent(dir: &std::path::Path, secret: &[u8]) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let entry = entry.unwrap();
        let kind = entry.file_type().unwrap();
        if kind.is_dir() {
            assert_secret_absent(&entry.path(), secret);
        } else if kind.is_file() && entry.file_name() != "instance.lock" {
            // Only the engine may open its exclusive ownership lock.
            // SQLite locks part of its files for the length of a write.
            let deadline = Instant::now() + Duration::from_secs(10);
            let bytes = loop {
                match std::fs::read(entry.path()) {
                    Ok(bytes) => break bytes,
                    Err(error) if error.raw_os_error() == Some(33) && Instant::now() < deadline => {
                        std::thread::sleep(Duration::from_millis(20));
                    }
                    Err(error) => panic!("could not scan {}: {error}", entry.path().display()),
                }
            };
            assert!(
                !bytes.windows(secret.len()).any(|slice| slice == secret),
                "plaintext credential in {}",
                entry.path().display()
            );
        }
    }
}

#[test]
fn a_command_that_starts_the_engine_returns_at_once_to_a_script_reading_its_output() {
    // No engine yet: the command starts one, which then stays for its idle
    // grace. The engine must not hold the script's pipe open that long.
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    let run = |args: &[&str]| {
        Command::new(EXE)
            .args(args)
            .env("FETCHPATH_APP_DATA_DIR", &data)
            .stdin(Stdio::null())
            .output()
            .unwrap()
    };
    let started = Instant::now();
    let listed = run(&["ls"]);
    let took = started.elapsed();
    let stopped = run(&["engine", "stop"]);
    assert_eq!(code(&listed), 0, "{}", text(&listed.stderr));
    assert_eq!(text(&listed.stdout).trim(), "No downloads.");
    assert!(
        took < Duration::from_secs(15),
        "the script waited {took:?} for the engine to let go of its output"
    );
    assert_eq!(code(&stopped), 0);
}

#[test]
fn a_damaged_inbox_file_is_reported_by_inbox_and_engine_status() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    std::fs::create_dir_all(&data).unwrap();
    std::fs::write(data.join("inbox-v1.json"), [0xff, 0xfe, 0x00]).unwrap();
    let run = |args: &[&str]| {
        Command::new(EXE)
            .args(args)
            .env("FETCHPATH_APP_DATA_DIR", &data)
            .stdin(Stdio::null())
            .output()
            .unwrap()
    };
    let inbox = run(&["inbox"]);
    let status = run(&["engine", "status"]);
    let json = run(&["engine", "status", "--json"]);
    let stopped = run(&["engine", "stop"]);
    assert_eq!(code(&inbox), 0, "{}", text(&inbox.stderr));
    assert!(text(&inbox.stderr).contains("inbox-v1.json.corrupt-"));
    assert_eq!(
        text(&inbox.stdout).trim(),
        "Nothing has been offered to you."
    );
    assert!(text(&status.stdout).contains("inbox-v1.json.corrupt-"));
    assert!(text(&json.stdout).contains("\"inbox_notice\""));
    assert_eq!(code(&stopped), 0);
}

#[test]
fn without_a_terminal_the_interactive_mode_prints_help_and_exits_2() {
    let data = tempfile::tempdir().unwrap();
    for args in [&[][..], &["--plain"][..], &["--json"][..]] {
        let output = Command::new(EXE)
            .args(args)
            .env("FETCHPATH_APP_DATA_DIR", data.path())
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert_eq!(code(&output), 2, "{args:?}");
        assert!(output.stdout.is_empty());
        assert!(text(&output.stderr).contains("Usage:"), "{args:?}");
    }
    // It never reached for the engine, so it made no data folder.
    assert_eq!(std::fs::read_dir(data.path()).unwrap().count(), 0);
}

#[test]
fn tools_say_what_is_missing_and_never_install_from_a_script_without_yes() {
    let home = Home::new();
    let status = home.run(&["tools"]);
    assert_eq!(code(&status), 0);
    let said = text(&status.stdout);
    assert!(said.contains("not set up"), "{said}");
    assert!(said.contains("yt-dlp") && said.contains("ffmpeg"), "{said}");
    assert!(said.contains("fetchpath tools install"), "{said}");

    let install = home.run(&["tools", "install"]);
    assert_eq!(code(&install), 2);
    let said = text(&install.stdout);
    assert!(said.contains("Unlicense") && said.contains("GPL"), "{said}");
    assert!(text(&install.stderr).contains("--yes"));
    assert!(
        !home.dir.path().join("data").join("media-tools").exists(),
        "nothing was downloaded"
    );
    assert_eq!(code(&home.run(&["tools", "use", "nowhere-at-all"])), 2);
}

#[test]
fn rules_place_downloads_explain_themselves_and_can_require_a_checksum() {
    let home = Home::new();
    let base = server(body(30_000), Duration::from_millis(1));
    let sorted = home.out().join("sorted");
    std::fs::create_dir_all(&sorted).unwrap();
    let sorted_arg = sorted.display().to_string();

    let added = home.run(&[
        "rules",
        "add",
        "--name",
        "Archives",
        "--type",
        "zip",
        "--min-size",
        "20KB",
        "--folder",
        &sorted_arg,
    ]);
    assert_eq!(added.status.code(), Some(0), "{}", text(&added.stderr));
    assert!(text(&added.stdout).contains("Rule 1 (Archives): a .zip file, 20.0 KiB or more"));
    let guarded = home.run(&["rules", "add", "--type", "iso", "--require-checksum"]);
    assert_eq!(guarded.status.code(), Some(0), "{}", text(&guarded.stderr));
    let refused = home.run(&["rules", "add", "--folder", &sorted_arg]);
    assert_eq!(refused.status.code(), Some(2), "a rule needs a condition");

    let tested = home.run(&["rules", "test", &format!("{base}/pack.zip")]);
    let said = text(&tested.stdout);
    assert!(
        said.contains("Rule 1 (Archives) decides: save in"),
        "{said}"
    );
    assert!(
        said.contains("the file is a .zip; 29.3 KiB is at least 20.0 KiB"),
        "{said}"
    );

    // Without --to, the engine puts it where the rule says.
    let saved = home.run(&["add", &format!("{base}/pack.zip"), "--wait", "--quiet"]);
    assert_eq!(saved.status.code(), Some(0), "{}", text(&saved.stderr));
    assert_eq!(
        std::fs::read(sorted.join("pack.zip")).unwrap(),
        body(30_000)
    );

    // The second rule refuses an .iso without a checksum.
    let unchecked = home.run(&["add", &format!("{base}/disc.iso")]);
    assert_ne!(unchecked.status.code(), Some(0));
    assert!(
        text(&unchecked.stderr).contains("requires a SHA-256"),
        "{}",
        text(&unchecked.stderr)
    );

    let removed = home.run(&["rules", "rm", "1"]);
    assert!(!text(&removed.stdout).contains("Archives"));
}

/// FP-061: an agent's requests outside its folders wait for the person, who
/// answers them from the command line (the terminal's `/approve` and
/// `/deny` and its approval card send the same commands).
#[test]
fn an_agent_request_is_approved_and_denied_from_the_command_line() {
    use fetchpath_protocol::command::{
        Command as Wire, ConflictPolicy, DestinationIntent, JobInput, JobRequest,
    };
    use fetchpath_protocol::launch::{self, EngineHome};
    use fetchpath_protocol::message::CommandResult;
    use fetchpath_protocol::model::JobState;
    use fetchpath_protocol::pipe::Limits;
    use fetchpath_protocol::principal::{AgentName, AgentPolicy, Principal};
    use fetchpath_protocol::{ClientId, EngineClient, SensitiveUrl, Timestamp};

    let home = Home::new();
    let data = EngineHome::at(home.dir.path().join("data"));
    let granted = home.dir.path().join("granted");
    std::fs::create_dir_all(&granted).unwrap();
    let person = launch::attach(&data, Limits::default()).unwrap();
    person
        .send(
            &ClientId::random(),
            Wire::SetAgentPolicy {
                agent: AgentName::try_from("helper").unwrap(),
                policy: Some(AgentPolicy {
                    folders: vec![granted.display().to_string()],
                    ..AgentPolicy::default()
                }),
            },
        )
        .unwrap();
    let agent = launch::attach(&data, Limits::default())
        .unwrap()
        .with_principal(Principal::try_from("agent:helper").unwrap());
    // Scheduled an hour ahead, so an approved request waits instead of
    // reaching for a server.
    let later = Some(Timestamp::from_unix_ms(
        Timestamp::now().unix_ms() + 3_600_000,
    ));
    let ask = |name: &str| {
        let request = JobRequest::File {
            input: JobInput::Url {
                url: SensitiveUrl::try_from(format!("http://127.0.0.1:9/{name}")).unwrap(),
            },
            destination: DestinationIntent {
                path: home.out().join(name).display().to_string(),
                conflict: ConflictPolicy::Ask,
            },
            not_before: later,
            expected_sha256: None,
        };
        match agent
            .send(&ClientId::random(), Wire::CreateJob { request })
            .unwrap()
        {
            CommandResult::Job { job } => job,
            other => panic!("not a job: {other:?}"),
        }
    };
    let approved = ask("approve-me.bin");
    let denied = ask("deny-me.bin");
    assert_eq!(approved.state, JobState::AwaitingApproval);
    let id = |job: &fetchpath_protocol::JobSnapshot| job.job_id.as_str()[..8].to_owned();

    // `fetchpath approvals` lists both requests as the terminal's card does.
    let output = home.run(&["approvals"]);
    assert_eq!(code(&output), 0, "{}", text(&output.stderr));
    let listed = text(&output.stdout);
    assert_eq!(listed.matches("the agent helper").count(), 2, "{listed}");
    assert!(
        listed.contains("outside the folders you let it use"),
        "{listed}"
    );
    let (exit, lines) = home.json(&["approvals", "--json"]);
    assert_eq!(exit, 0);
    assert_eq!(lines[0]["jobs"].as_array().unwrap().len(), 2);

    let output = home.run(&["approve", &id(&approved)]);
    assert_eq!(code(&output), 0, "{}", text(&output.stderr));
    assert!(
        text(&output.stdout).starts_with("Approved "),
        "{}",
        text(&output.stdout)
    );
    let output = home.run(&["deny", &id(&denied)]);
    assert_eq!(code(&output), 0, "{}", text(&output.stderr));
    assert!(
        text(&output.stdout).contains("it will not download"),
        "{}",
        text(&output.stdout)
    );

    let states: Vec<(String, String)> = home
        .jobs()
        .iter()
        .map(|job| {
            (
                job["job_id"].as_str().unwrap()[..8].to_owned(),
                job["state"].as_str().unwrap().to_owned(),
            )
        })
        .collect();
    assert!(
        states.contains(&(id(&approved), "queued".to_owned())),
        "{states:?}"
    );
    assert!(
        states.contains(&(id(&denied), "cancelled".to_owned())),
        "{states:?}"
    );

    // Nothing is waiting any more, so answering again is refused.
    let again = home.run(&["approve", &id(&approved)]);
    assert_ne!(code(&again), 0);
}

/// `fetchpath agents` grants, limits and revokes an agent's access, which
/// the engine then applies (FP-066).
#[test]
fn agents_are_granted_limited_and_revoked_from_the_command_line() {
    let home = Home::new();
    let granted = home.dir.path().join("granted");
    let second = home.dir.path().join("second");
    std::fs::create_dir_all(&granted).unwrap();
    std::fs::create_dir_all(&second).unwrap();
    let granted_arg = granted.display().to_string();
    let second_arg = second.display().to_string();

    let output = home.run(&["agents"]);
    assert_eq!(code(&output), 0);
    assert!(text(&output.stdout).contains("No agent has access yet"));

    let output = home.run(&["agents", "grant", "helper", &granted_arg, &second_arg]);
    assert_eq!(code(&output), 0, "{}", text(&output.stderr));
    assert!(text(&output.stdout).contains(&granted_arg));

    // A missing folder and a bad name are refused.
    let missing = home.dir.path().join("missing").display().to_string();
    assert_eq!(code(&home.run(&["agents", "grant", "helper", &missing])), 2);
    assert_eq!(
        code(&home.run(&["agents", "grant", "Bad Name", &granted_arg])),
        2
    );

    let (exit, lines) = home.json(&[
        "agents",
        "limit",
        "helper",
        "--size",
        "10MB",
        "--per-hour",
        "5",
        "--json",
    ]);
    assert_eq!(exit, 0);
    let policy = &lines[0]["policies"][0]["policy"];
    assert_eq!(lines[0]["policies"][0]["agent"], "helper");
    assert_eq!(policy["max_bytes"], 10 * 1024 * 1024);
    assert_eq!(policy["max_new_jobs_per_hour"], 5);
    assert_eq!(policy["folders"].as_array().unwrap().len(), 2);

    // Automatic mode (contract D7) keeps folders and limits, and a later
    // limit change keeps it on.
    let (exit, lines) = home.json(&["agents", "auto", "helper", "on", "--json"]);
    assert_eq!(exit, 0);
    let policy = &lines[0]["policies"][0]["policy"];
    assert_eq!(policy["automatic"], true);
    assert_eq!(policy["max_new_jobs_per_hour"], 5);
    assert_eq!(policy["folders"].as_array().unwrap().len(), 2);
    let (_, lines) = home.json(&["agents", "limit", "helper", "--per-hour", "6", "--json"]);
    assert_eq!(lines[0]["policies"][0]["policy"]["automatic"], true);
    assert!(text(&home.run(&["agents"]).stdout).contains("automatic"));
    let (exit, lines) = home.json(&["agents", "auto", "helper", "off", "--json"]);
    assert_eq!(exit, 0);
    assert!(lines[0]["policies"][0]["policy"].get("automatic").is_none());
    assert_eq!(code(&home.run(&["agents", "auto", "helper", "maybe"])), 2);
    home.run(&["agents", "limit", "helper", "--per-hour", "5"]);

    // Taking one folder away keeps the other and the limits.
    let (exit, lines) = home.json(&["agents", "revoke", "helper", &second_arg, "--json"]);
    assert_eq!(exit, 0);
    let policy = &lines[0]["policies"][0]["policy"];
    assert_eq!(policy["folders"], serde_json::json!([granted_arg]));
    assert_eq!(policy["max_new_jobs_per_hour"], 5);
    assert_eq!(
        code(&home.run(&["agents", "revoke", "helper", &second_arg])),
        2
    );

    // Revoking the agent removes it.
    let output = home.run(&["agents", "revoke", "helper"]);
    assert_eq!(code(&output), 0, "{}", text(&output.stderr));
    assert!(text(&output.stdout).contains("No agent has access yet"));

    // Permission modes (`ask`, `scoped`, `auto`, `full`) round-trip through the engine.
    let (exit, lines) = home.json(&["agents", "mode", "helper", "full", "--json"]);
    assert_eq!(exit, 0);
    assert_eq!(
        lines[0]["policies"][0]["policy"]["permission_mode"],
        "full_access"
    );
    assert_eq!(lines[0]["policies"][0]["policy"]["automatic"], true);
    assert!(text(&home.run(&["agents"]).stdout).contains("[full-access]"));

    let (exit, lines) = home.json(&["agents", "mode", "helper", "ask", "--json"]);
    assert_eq!(exit, 0);
    assert_eq!(lines[0]["policies"][0]["policy"]["permission_mode"], "ask");
    assert!(text(&home.run(&["agents"]).stdout).contains("[ask]"));

    let (exit, lines) = home.json(&["agents", "mode", "helper", "scoped", "--json"]);
    assert_eq!(exit, 0);
    assert!(
        lines[0]["policies"][0]["policy"]
            .get("permission_mode")
            .is_none()
    );
    assert_eq!(code(&home.run(&["agents", "mode", "helper", "bogus"])), 2);
}

#[test]
fn always_on_is_turned_on_and_off_from_the_command_line() {
    let home = Home::new();
    let output = home.run(&["hub"]);
    assert_eq!(code(&output), 0, "{}", text(&output.stderr));
    assert!(text(&output.stdout).contains("Always on is off"));

    let output = home.run(&["hub", "on"]);
    assert_eq!(code(&output), 0, "{}", text(&output.stderr));
    assert!(text(&output.stdout).contains("not a Windows service"));
    let (_, lines) = home.json(&["settings", "--json"]);
    assert_eq!(lines[0]["view"]["settings"]["hub_mode"], true);
    assert_eq!(
        lines[0]["view"]["settings"]["start_engine_at_sign_in"],
        true
    );

    let output = home.run(&["hub", "off"]);
    assert_eq!(code(&output), 0);
    assert!(text(&output.stdout).contains("Always on is off"));
    assert_eq!(code(&home.run(&["hub", "maybe"])), 2);
}

#[test]
fn help_topics_typo_suggestions_and_shell_completions_work_without_starting_engine() {
    let data = tempfile::tempdir().unwrap();
    let run = |args: &[&str]| {
        Command::new(EXE)
            .args(args)
            .env("FETCHPATH_APP_DATA_DIR", data.path())
            .stdin(Stdio::null())
            .output()
            .unwrap()
    };

    let help_add = run(&["help", "add"]);
    assert_eq!(code(&help_add), 0, "{}", text(&help_add.stderr));
    assert!(text(&help_add.stdout).contains("Usage: fetchpath add"));

    let ls_flag_help = run(&["ls", "--help"]);
    assert_eq!(code(&ls_flag_help), 0, "{}", text(&ls_flag_help.stderr));
    assert!(text(&ls_flag_help.stdout).contains("--finished"));
    assert!(text(&ls_flag_help.stdout).contains("--approvals"));

    let typo = run(&["stauts"]);
    assert_eq!(code(&typo), 2);
    assert!(
        text(&typo.stderr).contains("Did you mean `status`?"),
        "{}",
        text(&typo.stderr)
    );

    let pwsh = run(&["completions", "powershell"]);
    assert_eq!(code(&pwsh), 0, "{}", text(&pwsh.stderr));
    assert!(text(&pwsh.stdout).contains("Register-ArgumentCompleter"));

    let bad_shell = run(&["completions", "tcsh"]);
    assert_eq!(code(&bad_shell), 2);

    // None of these needed the engine.
    assert_eq!(std::fs::read_dir(data.path()).unwrap().count(), 0);
}

#[test]
fn direct_url_shorthand_status_ls_filters_and_clean_work_end_to_end() {
    let home = Home::new();
    let base = server(body(4096), Duration::from_millis(1));
    let url = format!("{base}/quick.bin");
    let dest = home.out().display().to_string();

    // Direct URL shorthand (`fetchpath https://... --to ... --wait`) forwards to `add`.
    let added = home.run(&[&url, "--to", &dest, "--wait"]);
    assert_eq!(code(&added), 0, "{}", text(&added.stderr));
    assert!(home.out().join("quick.bin").is_file());

    // `status` and `status --json` report completed counts without errors.
    let status_out = home.run(&["status"]);
    assert_eq!(code(&status_out), 0, "{}", text(&status_out.stderr));
    assert!(
        text(&status_out.stdout).contains("1 finished"),
        "{}",
        text(&status_out.stdout)
    );
    let (status_code, status_json) = home.json(&["status", "--json"]);
    assert_eq!(status_code, 0);
    assert_eq!(status_json[0]["queue"]["completed"], 1);

    // `ls --finished` finds the completed job; `--paused` and `--approvals` are empty.
    let (_, finished) = home.json(&["ls", "--finished", "--json"]);
    assert_eq!(finished[0]["jobs"].as_array().unwrap().len(), 1);
    let (_, paused) = home.json(&["ls", "--paused", "--json"]);
    assert_eq!(paused[0]["jobs"].as_array().unwrap().len(), 0);
    let (_, approvals) = home.json(&["ls", "--approvals", "--json"]);
    assert_eq!(approvals[0]["jobs"].as_array().unwrap().len(), 0);

    // `clean` clears the completed job from the queue list while keeping the file on disk.
    let cleaned = home.run(&["clean"]);
    assert_eq!(code(&cleaned), 0, "{}", text(&cleaned.stderr));
    assert!(
        text(&cleaned.stdout).contains("Removed 1 download from the list"),
        "{}",
        text(&cleaned.stdout)
    );
    assert!(home.out().join("quick.bin").is_file());
    let (_, after) = home.json(&["ls", "--json"]);
    assert_eq!(after[0]["jobs"].as_array().unwrap().len(), 0);

    // `cancel all` is refused so users cannot wipe active downloads accidentally.
    let bad_cancel = home.run(&["cancel", "all"]);
    assert_eq!(code(&bad_cancel), 2);
}
