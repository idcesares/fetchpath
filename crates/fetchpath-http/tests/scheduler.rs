//! The stream-first scheduler against real sockets: first-response rules,
//! range splitting, stalls, retries, throttling and cancellation.

use fetchpath_http::{
    GlobalBudget, RequestContext, ResumePoint, Scheduler, SegmentMonitor, TransferError,
    TransferLimits, TransferReport, transfer_resumable,
};
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::io::{self, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

/// Real h2c, with either one token bucket per TCP session or one shared
/// bucket for the whole origin. Equal stream pacing cannot reveal which
/// limit is in force; the production scheduler has to measure another socket.
const H2_POOL_FIXTURE: &str = r#"
const http2 = require('node:http2');
const server = http2.createServer();
const sessions = new Set();
const perConnection = process.argv[1] === 'connection';
// Keep the connection-limited transfer alive for baseline and two gain
// windows even when the shared CI runner delays a measurement boundary.
const total = (Number(process.argv[2]) || (perConnection ? 16 : 8)) * 1024 * 1024;
const chunk = Buffer.alloc(16 * 1024, 7);
server.on('session', session => {
  const bucket = { streams: [], cursor: 0, tokens: 0, last: performance.now() };
  session.bucket = bucket;
  sessions.add(bucket);
  session.on('close', () => sessions.delete(bucket));
  session.on('error', () => {});
});
server.on('stream', (stream, headers) => {
  stream.on('error', () => {});
  const range = /^bytes=(\d+)-(\d*)$/.exec(headers.range || '');
  const start = range ? Number(range[1]) : 0;
  const end = range && range[2] ? Number(range[2]) : total - 1;
  const entry = {stream, left: end - start + 1};
  stream.respond({':status': range ? 206 : 200,
    'content-length': entry.left, 'etag': '"pool-fixture"',
    ...(range ? {'content-range': `bytes ${start}-${end}/${total}`} : {})});
  stream.session.bucket.streams.push(entry);
});
function send(bucket) {
  const now = performance.now();
  bucket.tokens = Math.min(65536, bucket.tokens + (now - bucket.last) * 1048576 / 1000);
  bucket.last = now;
  bucket.streams = bucket.streams.filter(x => !x.stream.destroyed && x.left > 0);
  if (!bucket.streams.length) return;
  while (bucket.tokens >= chunk.length && bucket.streams.length) {
    let sent = false;
    for (let n = 0; n < bucket.streams.length; n++) {
    const entry = bucket.streams[bucket.cursor++ % bucket.streams.length];
    if (entry.stream.writableLength > 65536) continue;
    const count = Math.min(chunk.length, entry.left);
    entry.stream.write(chunk.subarray(0, count));
    entry.left -= count;
    bucket.tokens -= count;
    if (!entry.left) entry.stream.end();
    sent = true;
    break;
    }
    if (!sent) break;
    bucket.streams = bucket.streams.filter(x => !x.stream.destroyed && x.left > 0);
  }
}
const globalBucket = {streams: [], cursor: 0, tokens: 0, last: performance.now()};
setInterval(() => {
  if (perConnection) for (const bucket of sessions) send(bucket);
  else {
    globalBucket.streams = [...sessions].flatMap(x => x.streams);
    send(globalBucket);
  }
}, 8);
server.listen(0, '127.0.0.1', () => console.log(`http://127.0.0.1:${server.address().port}/file`));
"#;

fn h2_pool_transfer(limit: &str) -> (TransferReport, Duration, Image) {
    h2_pool_transfer_sized(limit, if limit == "connection" { 16 } else { 8 }, 2, 25)
}

fn h2_pool_transfer_sized(
    limit: &str,
    mib: usize,
    max_lanes: usize,
    timeout_secs: u64,
) -> (TransferReport, Duration, Image) {
    use std::io::{BufRead, BufReader};
    use std::process::{Command, Stdio};
    struct Fixture(std::process::Child);
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let child = Command::new("node")
        .args(["-e", H2_POOL_FIXTURE, limit, &mib.to_string()])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("Node is required for the controlled HTTP/2 fixture");
    let mut fixture = Fixture(child);
    let mut url = String::new();
    BufReader::new(fixture.0.stdout.take().unwrap())
        .read_line(&mut url)
        .unwrap();
    let budget = GlobalBudget::new(max_lanes, max_lanes * MIB).unwrap();
    let context = RequestContext {
        http2_prior_knowledge: true,
        ..RequestContext::default()
    };
    let image = RefCell::new(Image::default());
    let started = Instant::now();
    let report = transfer_resumable(
        url.trim(),
        &context,
        TransferLimits {
            max_concurrency: max_lanes,
            min_segment_bytes: MIB,
            ..limits()
        },
        &budget,
        &SegmentMonitor::default(),
        None,
        || started.elapsed() > Duration::from_secs(timeout_secs),
        |chunk| image.borrow_mut().record(chunk.offset, chunk.bytes),
    )
    .unwrap();
    (report, started.elapsed(), image.into_inner())
}

#[test]
fn h2_per_connection_limit_gains_throughput_from_the_bounded_socket_trial() {
    let (report, elapsed, image) = h2_pool_transfer("connection");
    assert_eq!(image.bytes, vec![7; 16 * MIB]);
    assert_eq!(image.overlaps, 0);
    assert_eq!(report.budget.peak_active_requests, 2);
    let rates: Vec<f64> = report
        .observations
        .iter()
        .map(|window| window.bytes as f64 / window.elapsed_ms)
        .collect();
    assert!(
        rates.len() >= 3,
        "baseline plus two measured gains: {rates:?}"
    );
    assert!(
        rates[1] >= rates[0] * 1.15 && rates[2] >= rates[0] * 1.15,
        "two gains: {rates:?}"
    );
    assert!(
        elapsed < Duration::from_secs(14),
        "independent sockets must beat the roughly 16-second single-session cap: {elapsed:?}"
    );
    assert_eq!(
        report.connections_opened, 2,
        "accepted trial reuses its two sockets"
    );
    assert_eq!(
        report.replacements, 0,
        "a pool experiment is not an unhealthy-lane replacement"
    );
}

#[test]
fn h2_shared_origin_limit_rejects_the_socket_trial_and_never_reprobes() {
    let (report, _, image) = h2_pool_transfer("origin");
    assert_eq!(image.bytes, vec![7; 8 * MIB]);
    assert_eq!(image.overlaps, 0);
    assert_eq!(report.budget.peak_active_requests, 2);
    assert_eq!(
        report.connections_opened, 3,
        "one shared socket, one rejected trial, one shared rollback; no re-probe"
    );
    assert_eq!(report.replacements, 0);
}

#[test]
fn h2_per_connection_limit_unlocks_controller_beyond_two_lanes() {
    let (report, elapsed, image) = h2_pool_transfer_sized("connection", 36, 4, 35);
    assert_eq!(image.bytes, vec![7; 36 * MIB]);
    assert_eq!(image.overlaps, 0);
    assert_eq!(
        report.final_concurrency, 4,
        "controller must unlock and scale to 4 lanes after H2 socket trial succeeds: {report:?}"
    );
    assert_eq!(report.connections_opened, 4);
    assert_eq!(report.replacements, 0);
    assert!(
        elapsed < Duration::from_secs(24),
        "4 independent sockets should beat 2-socket (~18s+) and 1-socket (~36s) caps: {elapsed:?}"
    );
}

const MIB: usize = 1024 * 1024;

// -- a test server -----------------------------------------------------------

struct Req {
    /// Index of the request across all connections, from zero.
    index: usize,
    range: Option<(usize, Option<usize>)>,
}

struct Reply {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
    pace: Duration,
    chunk: usize,
    /// Send this many body bytes, then close.
    cut_after: Option<usize>,
    /// Send this many body bytes, then wait until the server is released.
    hold_after: Option<usize>,
    /// Read the request and never answer it.
    silent: bool,
    initial_delay: Duration,
    /// Optional shared pacing clock across concurrent connections (origin cap).
    shared_gate: Option<Arc<Mutex<Instant>>>,
}

impl Reply {
    fn new(status: u16, body: Vec<u8>) -> Self {
        Self {
            status,
            headers: Vec::new(),
            body,
            pace: Duration::ZERO,
            chunk: 16 * 1024,
            cut_after: None,
            hold_after: None,
            silent: false,
            initial_delay: Duration::ZERO,
            shared_gate: None,
        }
    }

    fn header(mut self, name: &str, value: impl Into<String>) -> Self {
        self.headers.push((name.into(), value.into()));
        self
    }

    fn paced(mut self) -> Self {
        // About 30 MB/s per lane.
        self.pace = Duration::from_millis(2);
        self.chunk = 64 * 1024;
        self
    }
}

/// A 206 for `start..=end` of `body`.
fn partial(body: &[u8], etag: Option<&str>, start: usize, end: usize) -> Reply {
    let mut reply = Reply::new(206, body[start..=end].to_vec()).header(
        "Content-Range",
        format!("bytes {start}-{end}/{}", body.len()),
    );
    if let Some(etag) = etag {
        reply = reply.header("ETag", etag);
    }
    reply
}

/// The honest answer to any request for `body`.
fn honest(body: &[u8], etag: &str, req: &Req) -> Reply {
    match req.range {
        Some((start, end)) => {
            let end = end.unwrap_or(body.len() - 1).min(body.len() - 1);
            partial(body, Some(etag), start, end)
        }
        None => whole(body, etag),
    }
}

fn whole(body: &[u8], etag: &str) -> Reply {
    Reply::new(200, body.to_vec()).header("ETag", etag)
}

struct Server {
    url: String,
    requests: Arc<Mutex<Vec<String>>>,
    stop: Arc<AtomicBool>,
    release: Arc<AtomicBool>,
    worker: Option<thread::JoinHandle<()>>,
}

impl Server {
    fn requests(&self) -> Vec<String> {
        self.requests.lock().unwrap().clone()
    }

    fn count(&self) -> usize {
        self.requests.lock().unwrap().len()
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        self.release.store(true, Ordering::SeqCst);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn read_request(stream: &mut TcpStream) -> Option<String> {
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let mut request = Vec::new();
    let mut buffer = [0_u8; 1024];
    while !request.windows(4).any(|window| window == b"\r\n\r\n") {
        match stream.read(&mut buffer) {
            Ok(0) | Err(_) => return None,
            Ok(read) => request.extend_from_slice(&buffer[..read]),
        }
    }
    String::from_utf8(request).ok()
}

fn parse_range(request: &str) -> Option<(usize, Option<usize>)> {
    request.lines().find_map(|line| {
        let (name, value) = line.split_once(':')?;
        if !name.eq_ignore_ascii_case("range") {
            return None;
        }
        let (start, end) = value.trim().strip_prefix("bytes=")?.split_once('-')?;
        Some((start.parse().ok()?, end.parse().ok()))
    })
}

fn server(behaviour: impl Fn(&Req) -> Reply + Send + Sync + 'static) -> Server {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let url = format!("http://{}/fixture", listener.local_addr().unwrap());
    let requests = Arc::new(Mutex::new(Vec::new()));
    let stop = Arc::new(AtomicBool::new(false));
    let release = Arc::new(AtomicBool::new(false));
    let counter = Arc::new(AtomicUsize::new(0));
    let behaviour = Arc::new(behaviour);
    let (log, flag, released) = (
        Arc::clone(&requests),
        Arc::clone(&stop),
        Arc::clone(&release),
    );
    let worker = thread::spawn(move || {
        let mut handlers = Vec::new();
        while !flag.load(Ordering::SeqCst) {
            let Ok((mut stream, _)) = listener.accept() else {
                thread::sleep(Duration::from_millis(1));
                continue;
            };
            let (behaviour, log, counter, flag, released) = (
                Arc::clone(&behaviour),
                Arc::clone(&log),
                Arc::clone(&counter),
                Arc::clone(&flag),
                Arc::clone(&released),
            );
            handlers.push(thread::spawn(move || {
                stream.set_nonblocking(false).unwrap();
                // One request per connection: every reply says Connection: close.
                {
                    let Some(text) = read_request(&mut stream) else {
                        return;
                    };
                    let req = Req {
                        index: counter.fetch_add(1, Ordering::SeqCst),
                        range: parse_range(&text),
                    };
                    log.lock().unwrap().push(text);
                    let reply = behaviour(&req);
                    if reply.silent {
                        while !flag.load(Ordering::SeqCst) && !released.load(Ordering::SeqCst) {
                            thread::sleep(Duration::from_millis(5));
                        }
                        return;
                    }
                    thread::sleep(reply.initial_delay);
                    let reason = match reply.status {
                        206 => "Partial Content",
                        429 => "Too Many Requests",
                        _ => "Test",
                    };
                    let mut head = format!(
                        "HTTP/1.1 {} {reason}\r\nContent-Length: {}\r\nConnection: close\r\n",
                        reply.status,
                        reply.body.len()
                    );
                    for (name, value) in &reply.headers {
                        head.push_str(&format!("{name}: {value}\r\n"));
                    }
                    head.push_str("\r\n");
                    if stream.write_all(head.as_bytes()).is_err() {
                        return;
                    }
                    let limit = reply.cut_after.unwrap_or(reply.body.len());
                    let mut sent = 0;
                    for chunk in reply.body[..limit.min(reply.body.len())].chunks(reply.chunk) {
                        if flag.load(Ordering::SeqCst) {
                            return;
                        }
                        if reply.hold_after.is_some_and(|hold| sent >= hold) {
                            while !flag.load(Ordering::SeqCst) && !released.load(Ordering::SeqCst) {
                                thread::sleep(Duration::from_millis(5));
                            }
                        }
                        if stream.write_all(chunk).is_err() {
                            return;
                        }
                        sent += chunk.len();
                        if !reply.pace.is_zero() {
                            if let Some(gate) = &reply.shared_gate {
                                let wait = {
                                    let now = Instant::now();
                                    let mut next = gate.lock().unwrap();
                                    let target = (*next).max(now) + reply.pace;
                                    *next = target;
                                    target.saturating_duration_since(now)
                                };
                                if !wait.is_zero() {
                                    thread::sleep(wait);
                                }
                            } else {
                                thread::sleep(reply.pace);
                            }
                        }
                    }
                    // `Connection: close` was sent, so this ends the connection.
                }
            }));
        }
        for handler in handlers {
            let _ = handler.join();
        }
    });
    Server {
        url,
        requests,
        stop,
        release,
        worker: Some(worker),
    }
}

// -- the sink: an image of the file that refuses overlapping writes ------------

#[derive(Default)]
struct Image {
    bytes: Vec<u8>,
    extents: BTreeMap<u64, u64>,
    overlaps: usize,
}

impl Image {
    fn record(&mut self, offset: u64, data: &[u8]) -> io::Result<()> {
        let end = offset + data.len() as u64;
        if let Some((_, &before_end)) = self.extents.range(..end).next_back()
            && before_end > offset
        {
            self.overlaps += 1;
            return Err(io::Error::other("a byte was delivered twice"));
        }
        self.extents.insert(offset, end);
        if self.bytes.len() < end as usize {
            self.bytes.resize(end as usize, 0);
        }
        self.bytes[offset as usize..end as usize].copy_from_slice(data);
        Ok(())
    }

    /// Bytes in the image, whatever order they came in.
    fn written(&self) -> u64 {
        self.extents.iter().map(|(start, end)| end - start).sum()
    }
}

fn limits() -> TransferLimits {
    TransferLimits {
        scheduler: Scheduler::Stream,
        ..TransferLimits::default()
    }
}

fn fetch_with(
    server: &Server,
    limits: TransferLimits,
    resume: Option<&ResumePoint>,
    image: &RefCell<Image>,
) -> Result<TransferReport, TransferError> {
    let budget = GlobalBudget::new(8, 32 * MIB).unwrap();
    let monitor = SegmentMonitor::default();
    transfer_resumable(
        &server.url,
        &RequestContext::default(),
        limits,
        &budget,
        &monitor,
        resume,
        || false,
        |chunk| image.borrow_mut().record(chunk.offset, chunk.bytes),
    )
}

fn fetch(server: &Server) -> (Result<TransferReport, TransferError>, Image) {
    let image = RefCell::new(Image::default());
    let result = fetch_with(server, limits(), None, &image);
    (result, image.into_inner())
}

fn patterned(len: usize) -> Vec<u8> {
    (0..len).map(|index| (index % 251) as u8).collect()
}

// -- ranges ------------------------------------------------------------------

#[test]
fn redirects_are_resolved_once_and_ranges_use_the_pinned_target() {
    let body = patterned(12 * MIB);
    let served = body.clone();
    let target = server(move |req| honest(&served, "\"v1\"", req).paced());
    let location = target.url.clone();
    let origin = server(move |_| {
        Reply::new(302, b"redirect body is not file data".to_vec()).header("Location", &location)
    });
    let (result, image) = fetch(&origin);
    assert!(result.unwrap().peak_concurrency >= 2);
    assert_eq!(origin.count(), 1);
    assert!(target.count() >= 2);
    assert_eq!(image.bytes, body);
    assert_eq!(image.overlaps, 0);
}

#[test]
fn rejected_pins_re_resolve_and_check_the_new_identity() {
    for status in [403, 404, 410] {
        for changed in [0, 1, 2] {
            let body = patterned(12 * MIB);
            let mut served = body.clone();
            if changed == 2 {
                served.push(1);
            }
            let renewed = server(move |req| {
                honest(&served, if changed == 1 { "\"v2\"" } else { "\"v1\"" }, req).paced()
            });
            let old_body = body.clone();
            let expired = server(move |req| {
                if req.index == 0 {
                    honest(&old_body, "\"v1\"", req).paced()
                } else {
                    Reply::new(status, Vec::new())
                }
            });
            let (first, next) = (expired.url.clone(), renewed.url.clone());
            let origin = server(move |req| {
                Reply::new(302, Vec::new())
                    .header("Location", if req.index == 0 { &first } else { &next })
            });
            let (result, image) = fetch(&origin);
            if changed != 0 {
                assert!(
                    matches!(result, Err(TransferError::IdentityChanged(_))),
                    "{result:?}"
                );
            } else {
                result.unwrap();
                assert_eq!(image.bytes, body);
                assert_eq!(image.overlaps, 0);
            }
            assert_eq!(
                origin.count(),
                2,
                "one refresh resolver for status {status}"
            );
            assert!(renewed.count() > 0);
        }
    }
}

#[test]
fn expired_signed_url_is_refreshed_before_starting_another_range() {
    let body = patterned(12 * MIB);
    let served = body.clone();
    let renewed = server(move |req| honest(&served, "\"v1\"", req).paced());
    let old_body = body.clone();
    let expired = server(move |req| honest(&old_body, "\"v1\"", req).paced());
    let (first, next) = (format!("{}?Expires=1", expired.url), renewed.url.clone());
    let origin = server(move |req| {
        Reply::new(302, Vec::new()).header("Location", if req.index == 0 { &first } else { &next })
    });
    let (result, image) = fetch(&origin);
    result.unwrap();
    assert_eq!(origin.count(), 2);
    assert_eq!(
        expired.count(),
        1,
        "the expired URL only carried the opening stream"
    );
    assert_eq!(image.bytes, body);
}

#[test]
fn redirect_cache_expiry_is_honoured_and_repeated_rejected_targets_are_bounded() {
    let body = patterned(12 * MIB);
    let served = body.clone();
    let target = server(move |req| honest(&served, "\"v1\"", req).paced());
    let location = target.url.clone();
    let origin = server(move |_| {
        Reply::new(302, Vec::new())
            .header("Location", &location)
            .header("Cache-Control", "private, max-age=0")
    });
    let (result, image) = fetch(&origin);
    result.unwrap();
    assert!(origin.count() >= 2, "the redirect itself expires the pin");
    assert_eq!(image.bytes, body);

    let rejected = server(move |_| Reply::new(403, Vec::new()));
    let location = rejected.url.clone();
    let origin = server(move |_| Reply::new(302, Vec::new()).header("Location", &location));
    assert!(matches!(fetch(&origin).0, Err(TransferError::Rejected(_))));
    assert_eq!(
        origin.count(),
        4,
        "opening refreshes have a finite retry budget"
    );
    assert_eq!(rejected.count(), 4);
}

#[test]
fn cross_origin_redirect_and_pinned_ranges_strip_credentials_cookies_and_referer() {
    let served = patterned(12 * MIB);
    let target = server(move |req| honest(&served, "\"v1\"", req).paced());
    let mut location = url::Url::parse(&target.url).unwrap();
    location.set_username("injected").unwrap();
    location.set_password(Some("injected")).unwrap();
    let origin = server(move |_| {
        Reply::new(302, Vec::new())
            .header("Location", location.as_str())
            .header("Set-Cookie", "response=private; Path=/")
    });
    let mut initial = url::Url::parse(&origin.url).unwrap();
    initial.set_username("fixture").unwrap();
    initial.set_password(Some("private")).unwrap();
    let context = RequestContext {
        cookie_lines: vec!["127.0.0.1\tFALSE\t/\tFALSE\t0\tfixture\tprivate".into()],
        referer: Some("http://example.invalid/private".into()),
        ..RequestContext::default()
    };
    let budget = GlobalBudget::new(8, 32 * MIB).unwrap();
    transfer_resumable(
        initial.as_str(),
        &context,
        limits(),
        &budget,
        &SegmentMonitor::default(),
        None,
        || false,
        |_| Ok(()),
    )
    .unwrap();
    let sent = origin.requests()[0].to_ascii_lowercase();
    assert!(sent.contains("authorization:"));
    assert!(sent.contains("cookie:"));
    assert!(sent.contains("referer:"));
    assert!(target.count() >= 2);
    for sent in target.requests() {
        let sent = sent.to_ascii_lowercase();
        assert!(
            !sent.contains("authorization:"),
            "credentials crossed ports"
        );
        assert!(!sent.contains("cookie:"), "cookies crossed ports");
        assert!(!sent.contains("referer:"));
    }
}

#[test]
fn lanes_split_a_file_with_no_gap_and_no_overlap() {
    let body = patterned(12 * MIB);
    let served = body.clone();
    let server = server(move |req| honest(&served, "\"v1\"", req).paced());

    let (result, image) = fetch(&server);
    let report = result.unwrap();

    assert_eq!(image.bytes, body, "every byte, in the right place");
    assert_eq!(image.overlaps, 0);
    assert_eq!(image.written(), body.len() as u64);
    assert!(report.used_ranges);
    assert_eq!(report.bytes, body.len() as u64);
    assert!(report.peak_concurrency >= 2);
    let requests = server.requests();
    assert!(requests[0].contains("Range: bytes=0-\r\n"), "no probe byte");
    assert!(
        requests[1..]
            .iter()
            .all(|request| request.contains("If-Range: \"v1\"")),
        "later ranges carry the validator"
    );
}

#[test]
fn returning_to_the_original_origin_does_not_restore_secrets() {
    let return_url = Arc::new(Mutex::new(String::new()));
    let shared_url = Arc::clone(&return_url);
    let intermediate = server(move |_| {
        Reply::new(302, Vec::new()).header("Location", shared_url.lock().unwrap().clone())
    });
    let other_url = intermediate.url.clone();
    let body = patterned(12 * MIB);
    let origin = server(move |req| {
        if req.index == 0 {
            Reply::new(302, Vec::new()).header("Location", &other_url)
        } else {
            honest(&body, "\"v1\"", req).paced()
        }
    });
    *return_url.lock().unwrap() = origin.url.clone();
    let mut initial = url::Url::parse(&origin.url).unwrap();
    initial.set_username("fixture").unwrap();
    initial.set_password(Some("private")).unwrap();
    let context = RequestContext {
        cookie_lines: vec!["127.0.0.1\tFALSE\t/\tFALSE\t0\tfixture\tprivate".into()],
        referer: Some("http://example.invalid/private".into()),
        ..RequestContext::default()
    };
    let budget = GlobalBudget::new(8, 32 * MIB).unwrap();
    transfer_resumable(
        initial.as_str(),
        &context,
        limits(),
        &budget,
        &SegmentMonitor::default(),
        None,
        || false,
        |_| Ok(()),
    )
    .unwrap();
    assert!(
        origin.requests()[0]
            .to_ascii_lowercase()
            .contains("authorization:")
    );
    for sent in origin
        .requests()
        .into_iter()
        .skip(1)
        .chain(intermediate.requests())
    {
        let sent = sent.to_ascii_lowercase();
        assert!(!sent.contains("authorization:"));
        assert!(!sent.contains("cookie:"));
        assert!(!sent.contains("referer:"));
    }
}

#[test]
fn same_origin_redirect_keeps_the_cookie_engine_for_the_next_hop() {
    let origin = server(move |req| {
        if req.index == 0 {
            Reply::new(302, Vec::new())
                .header("Location", "/next")
                .header("Set-Cookie", "session=fixture; Path=/")
        } else {
            whole(b"file", "\"v1\"")
        }
    });
    let budget = GlobalBudget::new(8, 32 * MIB).unwrap();
    let context = RequestContext {
        cookie_lines: vec!["127.0.0.1\tFALSE\t/\tFALSE\t0\tinitial\tfixture".into()],
        ..RequestContext::default()
    };
    transfer_resumable(
        &origin.url,
        &context,
        limits(),
        &budget,
        &SegmentMonitor::default(),
        None,
        || false,
        |_| Ok(()),
    )
    .unwrap();
    let request = origin.requests()[1].to_ascii_lowercase();
    assert!(request.contains("session=fixture"));
    assert!(request.contains("initial=fixture"));
}

#[test]
fn a_remainder_under_the_adaptive_size_finishes_on_the_first_request() {
    let body = patterned(3 * MIB);
    let served = body.clone();
    let server = server(move |req| honest(&served, "\"v1\"", req));
    let point = ResumePoint {
        offset: MIB as u64,
        strong_etag: "\"v1\"".into(),
        expected_total: Some(body.len() as u64),
        completed_extents: Vec::new(),
    };
    let image = RefCell::new(Image::default());

    let report = fetch_with(&server, limits(), Some(&point), &image).unwrap();

    assert_eq!(server.count(), 1);
    assert_eq!(report.bytes, body.len() as u64);
    assert_eq!(&image.borrow().bytes[MIB..], &body[MIB..]);
    assert!(server.requests()[0].contains(&format!("Range: bytes={MIB}-\r\n")));
    assert!(server.requests()[0].contains("If-Range: \"v1\""));
}

#[test]
fn a_resume_of_a_large_remainder_uses_ranges() {
    let body = patterned(12 * MIB);
    let served = body.clone();
    let server = server(move |req| honest(&served, "\"v1\"", req).paced());
    let point = ResumePoint {
        offset: 2 * MIB as u64,
        strong_etag: "\"v1\"".into(),
        expected_total: Some(body.len() as u64),
        completed_extents: Vec::new(),
    };
    let image = RefCell::new(Image::default());

    let report = fetch_with(&server, limits(), Some(&point), &image).unwrap();

    assert!(report.used_ranges);
    assert!(server.count() > 1);
    assert_eq!(&image.borrow().bytes[2 * MIB..], &body[2 * MIB..]);
    assert_eq!(image.borrow().overlaps, 0);
}

// -- the first response (spec 4.1) ---------------------------------------------

#[test]
fn a_200_at_zero_is_streamed_in_one_request() {
    let body = patterned(2 * MIB);
    let served = body.clone();
    let server = server(move |_| whole(&served, "\"v1\""));

    let (result, image) = fetch(&server);
    let report = result.unwrap();

    assert_eq!(image.bytes, body);
    assert!(!report.used_ranges);
    assert_eq!(server.count(), 1);
    assert_eq!(report.strong_etag.as_deref(), Some("\"v1\""));
}

#[test]
fn a_capped_206_with_a_strong_etag_gives_the_rest_to_other_lanes() {
    let body = patterned(12 * MIB);
    let served = body.clone();
    let server = server(move |req| {
        if req.index == 0 {
            // Asked for the whole file, the server answers with 5 MiB.
            partial(&served, Some("\"v1\""), 0, 5 * MIB - 1).paced()
        } else {
            honest(&served, "\"v1\"", req).paced()
        }
    });

    let (result, image) = fetch(&server);

    result.unwrap();
    assert_eq!(image.bytes, body);
    assert_eq!(image.overlaps, 0);
    assert!(server.count() > 1);
}

#[test]
fn a_capped_206_without_a_strong_etag_asks_again_without_a_range() {
    let body = patterned(6 * MIB);
    let served = body.clone();
    let server = server(move |req| {
        if req.index == 0 {
            partial(&served, Some("W/\"v1\""), 0, 2 * MIB - 1)
        } else {
            Reply::new(200, served.clone())
        }
    });

    let (result, image) = fetch(&server);

    let report = result.unwrap();
    assert_eq!(image.bytes, body);
    assert!(!report.used_ranges);
    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    assert!(requests[0].contains("Range: bytes=0-"));
    assert!(
        !requests[1].contains("Range:"),
        "the second request is plain"
    );
}

#[test]
fn a_206_with_an_unknown_total_is_read_on_one_request() {
    let body = patterned(MIB);
    let served = body.clone();
    let server = server(move |_| {
        Reply::new(206, served.clone())
            .header("Content-Range", format!("bytes 0-{}/*", served.len() - 1))
            .header("ETag", "\"v1\"")
    });

    let (result, image) = fetch(&server);

    let report = result.unwrap();
    assert_eq!(image.bytes, body);
    assert!(!report.used_ranges);
    assert_eq!(report.total_bytes, None);
    assert_eq!(server.count(), 1);
}

#[test]
fn a_206_at_zero_without_a_strong_etag_is_read_sequentially() {
    let body = patterned(6 * MIB);
    let served = body.clone();
    let server = server(move |_| partial(&served, Some("W/\"v1\""), 0, served.len() - 1));

    let (result, image) = fetch(&server);

    let report = result.unwrap();
    assert_eq!(image.bytes, body);
    assert!(!report.used_ranges);
    assert_eq!(report.strong_etag, None);
    assert_eq!(server.count(), 1);
}

#[test]
fn a_416_at_zero_on_an_empty_resource_is_retried_once_plain() {
    let server = server(|req| {
        if req.index == 0 {
            Reply::new(416, Vec::new())
        } else {
            Reply::new(200, Vec::new())
        }
    });

    let (result, image) = fetch(&server);

    let report = result.unwrap();
    assert_eq!(report.bytes, 0);
    assert!(image.bytes.is_empty());
    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    assert!(!requests[1].contains("Range:"));
}

#[test]
fn a_416_that_persists_after_the_plain_retry_is_an_error() {
    let server = server(|_| Reply::new(416, Vec::new()));
    let (result, _) = fetch(&server);
    assert!(matches!(result, Err(TransferError::Rejected(_))));
    assert_eq!(server.count(), 2, "one retry, no more");
}

fn resume_at(offset: usize, total: Option<usize>) -> ResumePoint {
    ResumePoint {
        offset: offset as u64,
        strong_etag: "\"v1\"".into(),
        expected_total: total.map(|total| total as u64),
        completed_extents: Vec::new(),
    }
}

#[test]
fn a_416_on_a_resume_is_an_identity_restart() {
    let server = server(|_| Reply::new(416, Vec::new()));
    let image = RefCell::new(Image::default());
    let point = resume_at(MIB, Some(2 * MIB));
    let result = fetch_with(&server, limits(), Some(&point), &image);
    assert!(matches!(result, Err(TransferError::IdentityChanged(_))));
    assert_eq!(image.borrow().written(), 0);
}

#[test]
fn a_200_on_a_resume_is_an_identity_restart_before_any_write() {
    let body = patterned(2 * MIB);
    let served = body.clone();
    let server = server(move |_| whole(&served, "\"v1\""));
    let image = RefCell::new(Image::default());
    let point = resume_at(MIB, Some(2 * MIB));
    let result = fetch_with(&server, limits(), Some(&point), &image);
    assert!(matches!(result, Err(TransferError::IdentityChanged(_))));
    assert_eq!(image.borrow().written(), 0, "the stream was not reused");
}

#[test]
fn a_resume_whose_total_or_validator_changed_is_an_identity_restart() {
    let body = patterned(2 * MIB);
    for (etag, recorded_total) in [
        ("\"v1\"", Some(2 * MIB + 1)), // the total differs from the checkpoint
        ("\"v2\"", Some(2 * MIB)),     // the validator differs
    ] {
        let served = body.clone();
        let server = server(move |req| honest(&served, etag, req));
        let image = RefCell::new(Image::default());
        let point = resume_at(MIB, recorded_total);
        let result = fetch_with(&server, limits(), Some(&point), &image);
        assert!(
            matches!(result, Err(TransferError::IdentityChanged(_))),
            "{etag} {recorded_total:?}"
        );
        assert_eq!(image.borrow().written(), 0);
    }
}

#[test]
fn a_later_lane_that_sees_another_representation_stops_the_transfer() {
    let body = patterned(12 * MIB);
    let served = body.clone();
    let server = server(move |req| {
        if req.index == 0 {
            honest(&served, "\"v1\"", req).paced()
        } else {
            honest(&served, "\"v2\"", req).paced()
        }
    });
    let (result, _) = fetch(&server);
    assert!(matches!(result, Err(TransferError::IdentityChanged(_))));
}

#[test]
fn a_later_200_without_a_validator_is_an_identity_change() {
    let body = patterned(12 * MIB);
    let served = body.clone();
    let server = server(move |req| {
        if req.index == 0 {
            honest(&served, "\"v1\"", req).paced()
        } else {
            Reply::new(200, served.clone())
        }
    });
    let (result, _) = fetch(&server);
    assert!(matches!(result, Err(TransferError::IdentityChanged(_))));
}

#[test]
fn a_node_that_ignores_ranges_is_retried_and_the_file_still_completes() {
    let body = patterned(12 * MIB);
    let served = body.clone();
    let server = server(move |req| {
        if req.index == 1 || req.index == 2 {
            // A second and third request answered by a node that ignores ranges.
            whole(&served, "\"v1\"").paced()
        } else {
            honest(&served, "\"v1\"", req).paced()
        }
    });

    let (result, image) = fetch(&server);

    let report = result.unwrap();
    assert_eq!(image.bytes, body);
    assert_eq!(image.overlaps, 0);
    assert!(report.retries >= 2);
}

// -- stalls and retries ---------------------------------------------------------

#[test]
fn a_stalled_lane_is_replaced_and_no_byte_arrives_twice() {
    let body = patterned(12 * MIB);
    let served = body.clone();
    let server = server(move |req| {
        let mut reply = honest(&served, "\"v1\"", req).paced();
        if req.index == 2 {
            // Half its body, then silence for as long as the test runs.
            reply.hold_after = Some(reply.body.len() / 2);
        }
        reply
    });
    let mut short_stall = limits();
    short_stall.stall_timeout = Duration::from_millis(300);
    let image = RefCell::new(Image::default());

    let report = fetch_with(&server, short_stall, None, &image).unwrap();

    assert_eq!(image.borrow().bytes, body);
    assert_eq!(image.borrow().overlaps, 0, "no byte was written twice");
    assert!(report.replacements >= 1, "{report:?}");
}

#[test]
fn a_server_that_never_sends_a_body_ends_the_attempt() {
    let body = patterned(12 * MIB);
    let served = body.clone();
    let server = server(move |req| {
        if req.index == 0 {
            honest(&served, "\"v1\"", req).paced()
        } else {
            Reply {
                silent: true,
                ..Reply::new(206, Vec::new())
            }
        }
    });
    let mut short_stall = limits();
    short_stall.stall_timeout = Duration::from_millis(150);
    let image = RefCell::new(Image::default());
    let started = Instant::now();

    let result = fetch_with(&server, short_stall, None, &image);

    assert!(
        matches!(result, Err(TransferError::Transport(_))),
        "{result:?}"
    );
    assert!(
        started.elapsed() < Duration::from_secs(20),
        "the attempt ended instead of cycling"
    );
}

#[test]
fn a_429_is_retried_after_the_pause_and_counted() {
    let body = patterned(12 * MIB);
    let served = body.clone();
    let server = server(move |req| {
        if req.index == 2 {
            Reply::new(429, Vec::new()).header("Retry-After", "0")
        } else {
            honest(&served, "\"v1\"", req).paced()
        }
    });

    let (result, image) = fetch(&server);

    let report = result.unwrap();
    assert_eq!(image.bytes, body);
    assert!(report.throttles >= 1);
    assert!(report.retries >= 1);
}

#[test]
fn a_503_before_the_first_byte_waits_for_retry_after() {
    let body = patterned(MIB);
    let served = body.clone();
    let server = server(move |req| {
        if req.index == 0 {
            Reply::new(503, Vec::new()).header("Retry-After", "1")
        } else {
            honest(&served, "\"v1\"", req)
        }
    });
    let started = Instant::now();

    let (result, image) = fetch(&server);

    result.unwrap();
    assert_eq!(image.bytes, body);
    assert!(started.elapsed() >= Duration::from_millis(900));
}

#[test]
fn an_error_status_on_the_first_request_is_reported_at_once() {
    for status in [403, 404, 500] {
        let server = server(move |_| Reply::new(status, b"no".to_vec()));
        let (result, _) = fetch(&server);
        match result {
            Err(TransferError::Rejected(detail)) => {
                assert_eq!(detail, format!("HTTP status {status}"));
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(server.count(), 1);
    }
}

#[test]
fn a_connection_that_cannot_be_made_is_reported_without_retrying() {
    // A port nothing listens on.
    let port = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let budget = GlobalBudget::new(8, 32 * MIB).unwrap();
    let monitor = SegmentMonitor::default();
    let result = transfer_resumable(
        &format!("http://127.0.0.1:{port}/x"),
        &RequestContext::default(),
        limits(),
        &budget,
        &monitor,
        None,
        || false,
        |_| Ok(()),
    );
    assert!(matches!(result, Err(TransferError::Rejected(_))));
}

// -- cancellation --------------------------------------------------------------

#[test]
fn cancelling_at_any_moment_stops_every_lane_and_never_double_writes() {
    let body = patterned(12 * MIB);
    let served = body.clone();
    let server = server(move |req| honest(&served, "\"v1\"", req).paced());
    for delay_ms in [0_u64, 5, 15, 40, 70, 110, 160, 220] {
        let cancelled = Arc::new(AtomicBool::new(false));
        let trigger = Arc::clone(&cancelled);
        let canceller = thread::spawn(move || {
            thread::sleep(Duration::from_millis(delay_ms));
            trigger.store(true, Ordering::SeqCst);
        });
        let image = RefCell::new(Image::default());
        let budget = GlobalBudget::new(8, 32 * MIB).unwrap();
        let monitor = SegmentMonitor::default();
        let started = Instant::now();
        let result = transfer_resumable(
            &server.url,
            &RequestContext::default(),
            limits(),
            &budget,
            &monitor,
            None,
            || cancelled.load(Ordering::SeqCst),
            |chunk| image.borrow_mut().record(chunk.offset, chunk.bytes),
        );
        canceller.join().unwrap();
        // A very early cancel can also land before the first byte; a late one
        // may find the file already complete.
        match result {
            Err(TransferError::Cancelled) => {}
            Ok(_) => assert_eq!(image.borrow().bytes, body),
            other => panic!("cancel at {delay_ms} ms: {other:?}"),
        }
        assert!(started.elapsed() < Duration::from_secs(5));
        assert_eq!(image.borrow().overlaps, 0);
        assert!(monitor.snapshot().is_empty(), "no lane is left in view");
        // Every lane is gone: the budget has all its permits back.
        assert_eq!(budget.snapshot().active_requests, 0);
    }
}

#[test]
fn measured_first_ttfb_allows_later_ranges_to_wait_beyond_the_stall_timeout() {
    let body = patterned(8 * MIB);
    let served = body.clone();
    let server = server(move |req| {
        let mut reply = honest(&served, "\"v1\"", req).paced();
        reply.initial_delay = Duration::from_millis(300);
        reply
    });
    let mut configured = limits();
    configured.stall_timeout = Duration::from_millis(150);
    let image = RefCell::new(Image::default());
    let report = fetch_with(&server, configured, None, &image).unwrap();
    assert_eq!(image.borrow().bytes, body);
    assert!(server.count() > 1, "later lanes were exercised");
    assert_eq!(report.replacements, 0, "TTFB is not a body stall");
}

#[test]
fn silence_exactly_at_the_first_claim_boundary_releases_the_owner() {
    let body = patterned(16 * MIB);
    let served = body.clone();
    let server = server(move |req| {
        let mut reply = honest(&served, "\"v1\"", req).paced();
        if req.index == 0 {
            // Initial claim is min(total/16, 2*min), here exactly 1 MiB.
            reply.hold_after = Some(MIB);
        }
        reply
    });
    let image = RefCell::new(Image::default());
    let started = Instant::now();
    let mut configured = limits();
    configured.stall_timeout = Duration::from_secs(30);
    let report = fetch_with(&server, configured, None, &image).unwrap();
    assert_eq!(image.borrow().bytes, body);
    assert!(started.elapsed() < Duration::from_secs(10));
    assert_eq!(
        report.replacements, 0,
        "complete owners need no stall timeout"
    );
}

#[test]
fn a_retry_after_over_sixty_seconds_is_not_silently_capped() {
    let server = server(|_| Reply::new(503, Vec::new()).header("Retry-After", "120"));
    let started = Instant::now();
    let budget = GlobalBudget::new(2, 4 * MIB).unwrap();
    let result = transfer_resumable(
        &server.url,
        &RequestContext::default(),
        limits(),
        &budget,
        &SegmentMonitor::default(),
        None,
        || {
            (server.count() > 0 && started.elapsed() >= Duration::from_millis(250))
                || started.elapsed() >= Duration::from_secs(5)
        },
        |_| Ok(()),
    );
    assert!(matches!(result, Err(TransferError::Cancelled)));
    assert_eq!(server.count(), 1);
}

#[test]
fn an_extreme_retry_after_is_an_error_without_a_clock_panic() {
    let server =
        server(|_| Reply::new(503, Vec::new()).header("Retry-After", u64::MAX.to_string()));
    let (result, _) = fetch(&server);
    assert!(
        matches!(result, Err(TransferError::Transport(detail)) if detail.contains("clock range"))
    );
    assert_eq!(server.count(), 1);
}

#[test]
fn starved_width_probe_reverts_when_prefix_lane_is_healthy() {
    let body = patterned(12 * MIB);
    let served = body.clone();
    let gate = Arc::new(Mutex::new(Instant::now()));
    let server = server(move |req| {
        let mut reply = honest(&served, "\"v1\"", req);
        // At ~1.25 MiB/s the 3.6 s horizon fits two 2 MiB claims with
        // ~0.5 MiB to spare. Leave the probe blocked for the full 2 s grace
        // before the frontier empties, even with some scheduling jitter.
        reply.chunk = 64 * 1024;
        reply.pace = Duration::from_millis(50);
        reply.shared_gate = Some(Arc::clone(&gate));
        reply
    });
    let mut configured = limits();
    configured.min_segment_bytes = 2 * MIB;
    configured.min_adaptive_bytes = (4 * MIB) as u64;
    configured.max_concurrency = 4;
    configured.max_ahead_seconds = 3.6;
    let image = RefCell::new(Image::default());
    let report = fetch_with(&server, configured, None, &image).unwrap();
    assert_eq!(image.borrow().bytes, body);
    assert_eq!(image.borrow().overlaps, 0);
    assert_eq!(
        report.peak_concurrency, 4,
        "controller should probe width=4 after width=2 baseline: {report:?}"
    );
    assert_eq!(
        report.final_concurrency, 2,
        "starved width probe should revert to 2 instead of stalling at 4: {report:?}"
    );
    assert_eq!(
        report.block_replacements, 0,
        "healthy prefix lane must not be replaced while probe is starved: {report:?}"
    );
    assert_eq!(report.replacements, 0);
}

#[test]
fn resuming_with_completed_extents_fetches_only_missing_gaps_without_overlap() {
    let body = patterned(12 * MIB);
    let served = body.clone();
    let server = server(move |req| honest(&served, "\"v1\"", req).paced());
    let point = ResumePoint {
        offset: (2 * MIB) as u64,
        strong_etag: "\"v1\"".into(),
        expected_total: Some(body.len() as u64),
        completed_extents: vec![
            ((4 * MIB) as u64, (6 * MIB) as u64),
            ((8 * MIB) as u64, (10 * MIB) as u64),
        ],
    };
    let image = RefCell::new(Image::default());
    // Seed the already-retained slices into the image so any duplicate write is caught.
    image.borrow_mut().record(0, &body[..2 * MIB]).unwrap();
    image
        .borrow_mut()
        .record((4 * MIB) as u64, &body[4 * MIB..6 * MIB])
        .unwrap();
    image
        .borrow_mut()
        .record((8 * MIB) as u64, &body[8 * MIB..10 * MIB])
        .unwrap();

    let report = fetch_with(&server, limits(), Some(&point), &image).unwrap();

    assert!(report.used_ranges);
    assert_eq!(report.bytes, body.len() as u64);
    assert_eq!(
        image.borrow().overlaps,
        0,
        "no retained extent re-delivered"
    );
    assert_eq!(image.borrow().bytes, body);
}

#[test]
fn resuming_at_zero_with_completed_extents_restarts_on_200_and_succeeds_on_matching_206() {
    let body = patterned(6 * MIB);
    let served = body.clone();
    let point = ResumePoint {
        offset: 0,
        strong_etag: "\"v1\"".into(),
        expected_total: Some(body.len() as u64),
        completed_extents: vec![((2 * MIB) as u64, (4 * MIB) as u64)],
    };

    // A 200 response when completed_extents are present must force IdentityChanged.
    let whole_server = server({
        let served = served.clone();
        move |_| whole(&served, "\"v1\"")
    });
    let image = RefCell::new(Image::default());
    let result = fetch_with(&whole_server, limits(), Some(&point), &image);
    assert!(matches!(result, Err(TransferError::IdentityChanged(_))));
    assert_eq!(image.borrow().written(), 0);

    // A 416 response when offset == 0 with completed_extents must also force
    // IdentityChanged immediately without issuing a plain GET retry.
    let bad_range_server = server(|_| Reply::new(416, Vec::new()));
    let image = RefCell::new(Image::default());
    let result = fetch_with(&bad_range_server, limits(), Some(&point), &image);
    assert!(matches!(result, Err(TransferError::IdentityChanged(_))));
    assert_eq!(bad_range_server.count(), 1);
    assert_eq!(image.borrow().written(), 0);

    // Matching 206 at offset 0 skips [2 MiB, 4 MiB) and completes cleanly.
    let range_server = server(move |req| honest(&served, "\"v1\"", req).paced());
    let image = RefCell::new(Image::default());
    image
        .borrow_mut()
        .record((2 * MIB) as u64, &body[2 * MIB..4 * MIB])
        .unwrap();
    let report = fetch_with(&range_server, limits(), Some(&point), &image).unwrap();
    assert_eq!(report.bytes, body.len() as u64);
    assert_eq!(image.borrow().overlaps, 0);
    assert_eq!(image.borrow().bytes, body);
}

#[test]
fn strong_last_modified_without_etag_authorizes_segmentation_and_if_range() {
    let body = patterned(12 * MIB);
    let lm = "Wed, 21 Oct 2015 07:28:00 GMT";
    let strong_date = "Thu, 26 Nov 2026 21:00:00 GMT";

    // Strong Last-Modified (Date - Last-Modified >= 1s) with NO ETag segments cleanly.
    let served = body.clone();
    let strong_server = server(move |req| {
        let (start, end) = match req.range {
            Some((start, end)) => (start, end.unwrap_or(served.len() - 1).min(served.len() - 1)),
            None => (0, served.len() - 1),
        };
        partial(&served, None, start, end)
            .header("Last-Modified", lm)
            .header("Date", strong_date)
            .paced()
    });
    let (result, image) = fetch(&strong_server);
    let report = result.unwrap();
    assert!(report.used_ranges, "strong Last-Modified should segment");
    assert!(strong_server.count() > 1);
    assert_eq!(report.strong_etag.as_deref(), Some(lm));
    assert_eq!(image.bytes, body);
    assert_eq!(image.overlaps, 0);
    assert!(
        strong_server.requests()[1..]
            .iter()
            .all(|req| req.contains(&format!("If-Range: {lm}"))),
        "later ranges must send Last-Modified as If-Range"
    );

    // Non-strong Last-Modified (Date == Last-Modified) stays single-stream.
    let served = body.clone();
    let same_sec_server = server(move |_| {
        partial(&served, None, 0, served.len() - 1)
            .header("Last-Modified", lm)
            .header("Date", lm)
    });
    let (result, image) = fetch(&same_sec_server);
    let report = result.unwrap();
    assert!(!report.used_ranges);
    assert_eq!(same_sec_server.count(), 1);
    assert_eq!(report.strong_etag, None);
    assert_eq!(image.bytes, body);

    // Explicit weak ETag stays single-stream even with strong Last-Modified + Date.
    let served = body.clone();
    let weak_etag_server = server(move |_| {
        partial(&served, Some("W/\"weak\""), 0, served.len() - 1)
            .header("Last-Modified", lm)
            .header("Date", strong_date)
    });
    let (result, image) = fetch(&weak_etag_server);
    let report = result.unwrap();
    assert!(!report.used_ranges);
    assert_eq!(weak_etag_server.count(), 1);
    assert_eq!(report.strong_etag, None);
    assert_eq!(image.bytes, body);
}

#[test]
fn sequential_plain_download_accepts_and_decodes_gzip_without_clipping() {
    // Valid RFC 1952 gzip of 32,768 'A' bytes (65 bytes on the wire).
    const GZIP_32K_A: &[u8] = &[
        31, 139, 8, 0, 0, 0, 0, 0, 0, 10, 237, 193, 129, 0, 0, 0, 0, 128, 32, 182, 253, 165, 22,
        169, 10, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
        0, 0, 0, 0, 24, 222, 222, 51, 103, 0, 128, 0, 0,
    ];
    let server =
        server(|_| Reply::new(200, GZIP_32K_A.to_vec()).header("Content-Encoding", "gzip"));
    let mut configured = limits();
    configured.scheduler = Scheduler::Plain;
    let image = RefCell::new(Image::default());
    let report = fetch_with(&server, configured, None, &image).unwrap();
    let req = server.requests()[0].to_ascii_lowercase();
    assert!(
        req.contains("accept-encoding:") && !req.contains("accept-encoding: identity"),
        "plain sequential transfer must advertise compression: {req}"
    );
    assert!(!report.used_ranges);
    assert_eq!(report.bytes, 32_768);
    assert_eq!(image.borrow().bytes, vec![b'A'; 32_768]);
}

#[test]
fn custom_headers_are_stripped_across_origins_while_user_agent_persists() {
    let body = patterned(6 * MIB);
    let served = body.clone();
    let target = server(move |req| honest(&served, "\"v1\"", req).paced());
    let target_url = target.url.clone();
    let origin = server(move |_| Reply::new(302, Vec::new()).header("Location", &target_url));

    let context = RequestContext {
        user_agent: Some("FetchpathTest/2.0".into()),
        custom_headers: vec![
            ("Authorization".into(), "Bearer origin-only-token".into()),
            ("X-Custom-Scope".into(), "initial-origin".into()),
        ],
        ..RequestContext::default()
    };
    let budget = GlobalBudget::new(8, 32 * MIB).unwrap();
    let image = RefCell::new(Image::default());
    transfer_resumable(
        &origin.url,
        &context,
        limits(),
        &budget,
        &SegmentMonitor::default(),
        None,
        || false,
        |chunk| image.borrow_mut().record(chunk.offset, chunk.bytes),
    )
    .unwrap();

    let first = origin.requests()[0].to_ascii_lowercase();
    assert!(first.contains("user-agent: fetchpathtest/2.0"));
    assert!(first.contains("authorization: bearer origin-only-token"));
    assert!(first.contains("x-custom-scope: initial-origin"));

    assert!(target.count() >= 1);
    for sent in target.requests() {
        let lower = sent.to_ascii_lowercase();
        assert!(lower.contains("user-agent: fetchpathtest/2.0"));
        assert!(
            !lower.contains("authorization:"),
            "Authorization header leaked cross-origin: {sent}"
        );
        assert!(
            !lower.contains("x-custom-scope:"),
            "custom header leaked cross-origin: {sent}"
        );
    }
    assert_eq!(image.borrow().bytes, body);
}

#[test]
fn global_and_per_job_pacer_enforces_rate_within_five_percent_without_starvation() {
    use fetchpath_http::{BandwidthPacer, TokenBucket};
    use std::sync::atomic::AtomicUsize;

    // 1) Single transfer paced at 512 KiB/s over a 5 s window (2.5 MiB payload).
    let rate_bps: u64 = 512 * 1024;
    let body = vec![0x5A; (rate_bps * 5) as usize];
    let body_srv = body.clone();
    let srv = server(move |req| honest(&body_srv, "\"v1\"", req));
    let global = Arc::new(TokenBucket::new(rate_bps));
    let context = RequestContext {
        pacer: Some(Arc::new(BandwidthPacer::single(Arc::clone(&global)))),
        ..RequestContext::default()
    };
    let budget = GlobalBudget::new(8, 32 * MIB).unwrap();
    let image = RefCell::new(Image::default());
    let started = Instant::now();
    transfer_resumable(
        &srv.url,
        &context,
        limits(),
        &budget,
        &SegmentMonitor::default(),
        None,
        || false,
        |chunk| image.borrow_mut().record(chunk.offset, chunk.bytes),
    )
    .unwrap();
    let elapsed = started.elapsed().as_secs_f64();
    assert_eq!(image.borrow().bytes, body);
    let observed_bps = body.len() as f64 / elapsed;
    let ratio = observed_bps / rate_bps as f64;
    assert!(
        (0.95..=1.05).contains(&ratio),
        "single-job 5s paced rate drifted outside +-5%: target={rate_bps} observed={observed_bps:.0} ratio={ratio:.4} elapsed={elapsed:.3}s"
    );

    // 2) Two concurrent transfers sharing one 512 KiB/s global bucket over ~5 s:
    //    combined rate holds within +-5% and neither job starves the other.
    let half_body = vec![0xA5; (rate_bps * 5 / 2) as usize];
    let half_a = half_body.clone();
    let half_b = half_body.clone();
    let server_a = server(move |req| honest(&half_a, "\"va\"", req));
    let server_b = server(move |req| honest(&half_b, "\"vb\"", req));
    let shared_global = Arc::new(TokenBucket::new(rate_bps));
    let bytes_a_at_mid = Arc::new(AtomicUsize::new(0));
    let bytes_b_at_mid = Arc::new(AtomicUsize::new(0));

    let url_a = server_a.url.clone();
    let url_b = server_b.url.clone();
    let g_a = Arc::clone(&shared_global);
    let g_b = Arc::clone(&shared_global);
    let mid_a = Arc::clone(&bytes_a_at_mid);
    let mid_b = Arc::clone(&bytes_b_at_mid);
    let expected_a = half_body.clone();
    let expected_b = half_body.clone();

    let concurrent_start = Instant::now();
    let t_a = thread::spawn(move || {
        let ctx = RequestContext {
            pacer: Some(Arc::new(BandwidthPacer::new(
                g_a,
                Some(Arc::new(TokenBucket::new(0))),
            ))),
            ..RequestContext::default()
        };
        let budget = GlobalBudget::new(8, 32 * MIB).unwrap();
        let img = RefCell::new(Image::default());
        transfer_resumable(
            &url_a,
            &ctx,
            limits(),
            &budget,
            &SegmentMonitor::default(),
            None,
            || false,
            |chunk| {
                mid_a.fetch_add(chunk.bytes.len(), Ordering::Relaxed);
                img.borrow_mut().record(chunk.offset, chunk.bytes)
            },
        )
        .unwrap();
        assert_eq!(img.borrow().bytes, expected_a);
        Instant::now()
    });
    let t_b = thread::spawn(move || {
        let ctx = RequestContext {
            pacer: Some(Arc::new(BandwidthPacer::new(
                g_b,
                Some(Arc::new(TokenBucket::new(0))),
            ))),
            ..RequestContext::default()
        };
        let budget = GlobalBudget::new(8, 32 * MIB).unwrap();
        let img = RefCell::new(Image::default());
        transfer_resumable(
            &url_b,
            &ctx,
            limits(),
            &budget,
            &SegmentMonitor::default(),
            None,
            || false,
            |chunk| {
                mid_b.fetch_add(chunk.bytes.len(), Ordering::Relaxed);
                img.borrow_mut().record(chunk.offset, chunk.bytes)
            },
        )
        .unwrap();
        assert_eq!(img.borrow().bytes, expected_b);
        Instant::now()
    });
    // Sample midpoint while both concurrent jobs are active to verify fairness.
    thread::sleep(Duration::from_millis(2500));
    let sample_a = bytes_a_at_mid.load(Ordering::Relaxed);
    let sample_b = bytes_b_at_mid.load(Ordering::Relaxed);
    let end_a = t_a.join().unwrap();
    let end_b = t_b.join().unwrap();
    let total_elapsed = end_a
        .max(end_b)
        .duration_since(concurrent_start)
        .as_secs_f64();
    let combined_bps = (half_body.len() * 2) as f64 / total_elapsed;
    let combined_ratio = combined_bps / rate_bps as f64;
    assert!(
        (0.95..=1.05).contains(&combined_ratio),
        "concurrent 5s paced rate drifted outside +-5%: target={rate_bps} observed={combined_bps:.0} ratio={combined_ratio:.4} elapsed={total_elapsed:.3}s"
    );
    let total_mid = (sample_a + sample_b).max(1) as f64;
    let share_a = sample_a as f64 / total_mid;
    let share_b = sample_b as f64 / total_mid;
    assert!(
        share_a >= 0.35 && share_b >= 0.35,
        "concurrent global pacing starved one job: share_a={share_a:.2} share_b={share_b:.2}"
    );
}

#[test]
fn hierarchical_pacer_enforces_tighter_per_job_limit_under_global_ceiling() {
    use fetchpath_http::{BandwidthPacer, TokenBucket};

    let global_rate: u64 = 1024 * 1024;
    let job_rate: u64 = 256 * 1024;
    let body = vec![0x3C; (job_rate * 2) as usize];
    let body_srv = body.clone();
    let srv = server(move |req| honest(&body_srv, "\"v1\"", req));
    let pacer = Arc::new(BandwidthPacer::new(
        Arc::new(TokenBucket::new(global_rate)),
        Some(Arc::new(TokenBucket::new(job_rate))),
    ));
    let context = RequestContext {
        pacer: Some(pacer),
        ..RequestContext::default()
    };
    let budget = GlobalBudget::new(8, 32 * MIB).unwrap();
    let image = RefCell::new(Image::default());
    let started = Instant::now();
    transfer_resumable(
        &srv.url,
        &context,
        limits(),
        &budget,
        &SegmentMonitor::default(),
        None,
        || false,
        |chunk| image.borrow_mut().record(chunk.offset, chunk.bytes),
    )
    .unwrap();
    let elapsed = started.elapsed().as_secs_f64();
    assert_eq!(image.borrow().bytes, body);
    let observed = body.len() as f64 / elapsed;
    let ratio = observed / job_rate as f64;
    assert!(
        (0.90..=1.10).contains(&ratio),
        "per-job cap should govern under higher global ceiling: target={job_rate} observed={observed:.0} ratio={ratio:.3}"
    );
}

#[test]
fn low_rate_live_downshift_on_multi_lane_transfer_does_not_trigger_false_stalls() {
    use fetchpath_http::{BandwidthPacer, MIN_BANDWIDTH_BYTES_PER_SECOND, TokenBucket};
    use std::sync::atomic::AtomicBool;

    // Start fast enough for multi-lane ramp (4 lanes, 16 KiB min_segment, 160 KiB total),
    // then downshift live to 16 KiB/s (MIN_BANDWIDTH_BYTES_PER_SECOND) once >= 64 KiB lands.
    // With stall_timeout = 1s, blocking sleeps inside write callbacks would trigger
    // false stall replacements and fail the transfer.
    let body = vec![0x77; 160 * 1024];
    let body_srv = body.clone();
    let srv = server(move |req| honest(&body_srv, "\"v1\"", req));
    let bucket = Arc::new(TokenBucket::new(0));
    let downshifted = Arc::new(AtomicBool::new(false));
    let context = RequestContext {
        pacer: Some(Arc::new(BandwidthPacer::single(Arc::clone(&bucket)))),
        ..RequestContext::default()
    };
    let mut lim = limits();
    lim.max_concurrency = 4;
    lim.min_segment_bytes = 16 * 1024;
    lim.min_adaptive_bytes = 32 * 1024;
    lim.stall_timeout = Duration::from_secs(1);

    let budget = GlobalBudget::new(8, 32 * MIB).unwrap();
    let image = RefCell::new(Image::default());
    let mut seen = 0usize;
    let bucket_cb = Arc::clone(&bucket);
    let flag_cb = Arc::clone(&downshifted);
    let report = transfer_resumable(
        &srv.url,
        &context,
        lim,
        &budget,
        &SegmentMonitor::default(),
        None,
        || false,
        |chunk| {
            seen += chunk.bytes.len();
            if seen >= 64 * 1024 && !flag_cb.swap(true, Ordering::Relaxed) {
                bucket_cb.set_rate(MIN_BANDWIDTH_BYTES_PER_SECOND);
            }
            image.borrow_mut().record(chunk.offset, chunk.bytes)
        },
    )
    .unwrap();
    assert!(downshifted.load(Ordering::Relaxed));
    assert_eq!(image.borrow().bytes, body);
    assert_eq!(
        report.replacements, 0,
        "pacing sleep must not trigger false stall replacements: {report:?}"
    );
}

struct KeepAliveServer {
    addr: std::net::SocketAddr,
    url_base: String,
    tcp_accepts: Arc<AtomicUsize>,
    requests: Arc<Mutex<Vec<String>>>,
    stop: Arc<AtomicBool>,
    worker: Option<thread::JoinHandle<()>>,
}

impl KeepAliveServer {
    fn start(
        body: Vec<u8>,
        handshake_delay: Duration,
        redirect_cookie_path: Option<&'static str>,
    ) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let tcp_accepts = Arc::new(AtomicUsize::new(0));
        let requests = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let accepts_w = Arc::clone(&tcp_accepts);
        let requests_w = Arc::clone(&requests);
        let stop_w = Arc::clone(&stop);
        let worker = thread::spawn(move || {
            let mut handlers = Vec::new();
            while !stop_w.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        accepts_w.fetch_add(1, Ordering::SeqCst);
                        let body = body.clone();
                        let requests = Arc::clone(&requests_w);
                        let stop = Arc::clone(&stop_w);
                        handlers.push(thread::spawn(move || {
                            let _ = stream.set_nonblocking(false);
                            // Head and body are separate writes: without this, Nagle waits
                            // for Linux's 40 ms delayed ACK on every reused connection.
                            let _ = stream.set_nodelay(true);
                            let _ = stream.set_read_timeout(Some(Duration::from_millis(250)));
                            if !handshake_delay.is_zero() {
                                thread::sleep(handshake_delay);
                            }
                            while !stop.load(Ordering::Relaxed) {
                                let Some(req) = read_keepalive_request(&mut stream, &stop) else {
                                    break;
                                };
                                let path = req
                                    .lines()
                                    .next()
                                    .and_then(|line| line.split_whitespace().nth(1))
                                    .unwrap_or("/")
                                    .to_owned();
                                requests.lock().unwrap().push(req);
                                if redirect_cookie_path == Some(path.as_str()) {
                                    let head = "HTTP/1.1 302 Found\r\n\
                                        Location: /final\r\n\
                                        Set-Cookie: sid=topsecret; Path=/\r\n\
                                        Content-Length: 0\r\n\
                                        Connection: keep-alive\r\n\r\n";
                                    if stream.write_all(head.as_bytes()).is_err() {
                                        break;
                                    }
                                    continue;
                                }
                                let head = format!(
                                    "HTTP/1.1 200 OK\r\n\
                                     ETag: \"ka-v1\"\r\n\
                                     Content-Length: {}\r\n\
                                     Connection: keep-alive\r\n\r\n",
                                    body.len()
                                );
                                if stream.write_all(head.as_bytes()).is_err()
                                    || stream.write_all(&body).is_err()
                                {
                                    break;
                                }
                            }
                        }));
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(2));
                    }
                    Err(_) => break,
                }
            }
            for h in handlers {
                let _ = h.join();
            }
        });
        Self {
            addr,
            url_base: format!("http://{addr}"),
            tcp_accepts,
            requests,
            stop,
            worker: Some(worker),
        }
    }

    fn accepts(&self) -> usize {
        self.tcp_accepts.load(Ordering::SeqCst)
    }

    fn requests(&self) -> Vec<String> {
        self.requests.lock().unwrap().clone()
    }
}

impl Drop for KeepAliveServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn read_keepalive_request(stream: &mut TcpStream, stop: &AtomicBool) -> Option<String> {
    let mut request = Vec::new();
    let mut buffer = [0_u8; 1024];
    while !request.windows(4).any(|w| w == b"\r\n\r\n") {
        if stop.load(Ordering::Relaxed) {
            return None;
        }
        match stream.read(&mut buffer) {
            Ok(0) => return None,
            Ok(n) => request.extend_from_slice(&buffer[..n]),
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                continue;
            }
            Err(_) => return None,
        }
    }
    String::from_utf8(request).ok()
}

#[test]
fn shared_pool_reuses_connections_across_50_small_same_host_files_and_cuts_wall_time() {
    use fetchpath_http::{ConnectionPool, PoolKey};

    let files = 50usize;
    let body = vec![0x4B; 16 * 1024];
    // 5 ms per-TCP-accept cost models real TCP/TLS handshake setup while
    // keep-alive socket reuse pays 0 ms setup cost.
    let handshake = Duration::from_millis(5);

    // 1) Isolated (no pool): 50 sequential files open 50 TCP connections.
    let srv_iso = KeepAliveServer::start(body.clone(), handshake, None);
    let budget = GlobalBudget::new(8, 32 * MIB).unwrap();
    let iso_start = Instant::now();
    let mut iso_connects = 0u32;
    for i in 0..files {
        let img = RefCell::new(Image::default());
        let report = transfer_resumable(
            &format!("{}/file-{i}.bin", srv_iso.url_base),
            &RequestContext::default(),
            limits(),
            &budget,
            &SegmentMonitor::default(),
            None,
            || false,
            |chunk| img.borrow_mut().record(chunk.offset, chunk.bytes),
        )
        .unwrap();
        assert_eq!(img.borrow().bytes, body);
        iso_connects += report.connections_opened;
    }
    let iso_elapsed = iso_start.elapsed();
    let iso_accepts = srv_iso.accepts();
    assert_eq!(iso_accepts, files);
    assert_eq!(iso_connects as usize, files);

    // 2) Pooled (shared ConnectionPartition): 50 sequential files reuse 1 TCP connection.
    let srv_pool = KeepAliveServer::start(body.clone(), handshake, None);
    let pool = ConnectionPool::new();
    let partition = pool.partition(PoolKey::public("user")).unwrap();
    let pooled_ctx = RequestContext {
        pool: Some(Arc::clone(&partition)),
        ..RequestContext::default()
    };
    let pool_start = Instant::now();
    let mut pool_connects = 0u32;
    for i in 0..files {
        let img = RefCell::new(Image::default());
        let report = transfer_resumable(
            &format!("{}/file-{i}.bin", srv_pool.url_base),
            &pooled_ctx,
            limits(),
            &budget,
            &SegmentMonitor::default(),
            None,
            || false,
            |chunk| img.borrow_mut().record(chunk.offset, chunk.bytes),
        )
        .unwrap();
        assert_eq!(img.borrow().bytes, body);
        pool_connects += report.connections_opened;
    }
    let pool_elapsed = pool_start.elapsed();
    let pool_accepts = srv_pool.accepts();
    assert_eq!(
        pool_accepts, 1,
        "expected 50 sequential small files to reuse 1 keep-alive connection"
    );
    assert_eq!(pool_connects, 1);
    let reduction = 1.0 - (pool_elapsed.as_secs_f64() / iso_elapsed.as_secs_f64());
    assert!(
        reduction >= 0.20,
        "expected >=20% wall-time reduction with shared pool: isolated={iso_elapsed:?} pooled={pool_elapsed:?} reduction={:.1}%",
        reduction * 100.0
    );

    // 3) Concurrent (4 worker threads, 50 files total) sharing the same partition.
    let srv_conc = KeepAliveServer::start(body.clone(), Duration::ZERO, None);
    let conc_pool = ConnectionPool::new();
    let conc_partition = conc_pool.partition(PoolKey::public("user")).unwrap();
    let next_file = Arc::new(AtomicUsize::new(0));
    let mut workers = Vec::new();
    for _ in 0..4 {
        let base = srv_conc.url_base.clone();
        let part = Arc::clone(&conc_partition);
        let counter = Arc::clone(&next_file);
        let expected = body.clone();
        workers.push(thread::spawn(move || {
            let budget = GlobalBudget::new(8, 32 * MIB).unwrap();
            let ctx = RequestContext {
                pool: Some(part),
                ..RequestContext::default()
            };
            loop {
                let i = counter.fetch_add(1, Ordering::Relaxed);
                if i >= files {
                    break;
                }
                let img = RefCell::new(Image::default());
                transfer_resumable(
                    &format!("{base}/conc-{i}.bin"),
                    &ctx,
                    limits(),
                    &budget,
                    &SegmentMonitor::default(),
                    None,
                    || false,
                    |chunk| img.borrow_mut().record(chunk.offset, chunk.bytes),
                )
                .unwrap();
                assert_eq!(img.borrow().bytes, expected);
            }
        }));
    }
    for w in workers {
        w.join().unwrap();
    }
    assert!(
        srv_conc.accepts() <= 6,
        "expected concurrent 4-worker batch of 50 files to reuse sockets (got {} TCP accepts)",
        srv_conc.accepts()
    );
}

#[test]
fn shared_pool_isolates_principals_credentials_and_redirect_cookies() {
    use fetchpath_http::{ConnectionPool, PoolKey};

    let body = vec![0x99; 8 * 1024];
    let srv = KeepAliveServer::start(body.clone(), Duration::ZERO, Some("/login-redirect"));
    let pool = ConnectionPool::new();
    let user_part = pool.partition(PoolKey::public("user")).unwrap();
    let agent_part = pool.partition(PoolKey::public("agent:helper")).unwrap();
    let budget = GlobalBudget::new(8, 32 * MIB).unwrap();

    let run_one = |url: &str, ctx: &RequestContext| -> u32 {
        let img = RefCell::new(Image::default());
        let report = transfer_resumable(
            url,
            ctx,
            limits(),
            &budget,
            &SegmentMonitor::default(),
            None,
            || false,
            |chunk| img.borrow_mut().record(chunk.offset, chunk.bytes),
        )
        .unwrap();
        assert_eq!(img.borrow().bytes, body);
        report.connections_opened
    };

    let user_ctx = RequestContext {
        pool: Some(Arc::clone(&user_part)),
        ..RequestContext::default()
    };
    let agent_ctx = RequestContext {
        pool: Some(Arc::clone(&agent_part)),
        ..RequestContext::default()
    };

    // 1) User job 1 opens 1 connection; user job 2 reuses it.
    assert_eq!(run_one(&format!("{}/u1", srv.url_base), &user_ctx), 1);
    assert_eq!(srv.accepts(), 1);
    assert_eq!(run_one(&format!("{}/u2", srv.url_base), &user_ctx), 0);
    assert_eq!(srv.accepts(), 1);

    // 2) Different principal ("agent:helper") MUST open its own connection and
    //    never reuse "user"'s pooled socket.
    assert_eq!(run_one(&format!("{}/a1", srv.url_base), &agent_ctx), 1);
    assert_eq!(srv.accepts(), 2);
    assert_eq!(run_one(&format!("{}/a2", srv.url_base), &agent_ctx), 0);
    assert_eq!(srv.accepts(), 2);

    // 3) Credentialed requests MUST NOT attach to the shared pool even if a
    //    caller passes `user_part`.
    let cookie_ctx = RequestContext {
        cookie_lines: vec!["127.0.0.1\tFALSE\t/\tFALSE\t0\tauth\tsecret".into()],
        pool: Some(Arc::clone(&user_part)),
        ..RequestContext::default()
    };
    assert_eq!(run_one(&format!("{}/c1", srv.url_base), &cookie_ctx), 1);
    assert_eq!(srv.accepts(), 3);

    let auth_header_ctx = RequestContext {
        custom_headers: vec![("Authorization".into(), "Bearer tok".into())],
        pool: Some(Arc::clone(&user_part)),
        ..RequestContext::default()
    };
    assert_eq!(
        run_one(&format!("{}/c2", srv.url_base), &auth_header_ctx),
        1
    );
    assert_eq!(srv.accepts(), 4);

    let referer_ctx = RequestContext {
        referer: Some("http://127.0.0.1/private".into()),
        pool: Some(Arc::clone(&user_part)),
        ..RequestContext::default()
    };
    assert_eq!(run_one(&format!("{}/c3", srv.url_base), &referer_ctx), 1);
    assert_eq!(srv.accepts(), 5);

    let userinfo_url = format!("http://alice:pw@{}/c4", srv.addr);
    assert_eq!(run_one(&userinfo_url, &user_ctx), 1);
    assert_eq!(srv.accepts(), 6);

    // 4) Uncredentialed URL that receives `Set-Cookie` on a 302 redirect detaches
    //    hop 2 from the shared pool and never leaks cookies to subsequent jobs.
    let _ = run_one(&format!("{}/login-redirect", srv.url_base), &user_ctx);
    let _ = run_one(&format!("{}/after-redirect", srv.url_base), &user_ctx);
    let after_req = srv
        .requests()
        .into_iter()
        .find(|req| req.starts_with("GET /after-redirect "))
        .expect("after-redirect request recorded");
    assert!(
        !after_req.to_ascii_lowercase().contains("topsecret"),
        "redirect-acquired cookie leaked across jobs: {after_req}"
    );
    assert!(
        !after_req.to_ascii_lowercase().contains("auth=secret"),
        "explicit cookie leaked into public pooled job: {after_req}"
    );
}
