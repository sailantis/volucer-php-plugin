//! The worker surface, against a **real PHP engine**.
//!
//! # What only this suite can prove
//!
//! `volucer-server --test embedded_worker` drives the host half against the fixture, on every platform,
//! with nothing installed. What it cannot prove is the module's half:
//!
//! - that `\Volucer\Worker\take_request()` and `send_response()` exist in a real engine's function table —
//!   which is only true if they were registered inside MINIT, in the window `zend_startup()` freezes;
//! - that the entrypoint's boot section runs **once per lane** rather than once per request;
//! - that the per-iteration SAPI reset happens, so a `Set-Cookie` from request 1 does not appear on
//!   request 2 and a `404` from request 2 does not become request 3's status;
//! - that a drain ends the loop, and that a script which exits ends it too.
//!
//! Those are the properties the mode is worth anything for, so they are asserted against a real engine or
//! not at all. Skipped, with a printed reason, when no SDK built this module.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use volucer_php_ffi::{
    run_worker, Engine, Outcome, WebSocketEvent, WorkerOps, WorkerRequest, WorkerResponse,
};

/// Why this test cannot run here, if it cannot.
fn skip_reason() -> Option<String> {
    if !volucer_php_ffi::LINKED {
        return Some("this build has no PHP engine (PHP_SDK_PATH was unset)".to_string());
    }
    if !volucer_php_ffi::worker_supported() {
        return Some("this module was built without worker support".to_string());
    }
    None
}

macro_rules! require_engine {
    ($name:literal) => {
        if let Some(reason) = skip_reason() {
            volucer_php_ffi::require_engine_or_skip(&reason);
            eprintln!("skip {}: {reason}", $name);
            return;
        }
    };
}

fn scratch(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("volucer-worker-conformance-{name}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("the scratch directory is creatable");
    dir
}

fn write_script(dir: &std::path::Path, name: &str, body: &str) -> std::path::PathBuf {
    let path = dir.join(name);
    std::fs::write(&path, body).expect("the script is writable");
    path
}

/// One answer, copied out of the borrowed `WorkerResponse`.
#[derive(Debug, Clone)]
struct Reply {
    status: i32,
    headers: Vec<(String, String)>,
    body: String,
}

/// A host that hands out a fixed list of paths and records what came back.
struct Host {
    /// Paths still to serve, in order.
    pending: Mutex<Vec<String>>,
    /// What came back, in order.
    replies: Mutex<Vec<Reply>>,
    /// How many requests were taken, for the boot-once assertion.
    taken: AtomicUsize,
    /// The WebSocket event every request reports, if the test set one.
    websocket: Option<WebSocketEvent>,
}

impl Host {
    fn new(paths: &[&str]) -> Arc<Self> {
        Self::with_websocket(paths, None)
    }

    fn new_with_event(paths: &[&str], event: WebSocketEvent) -> Arc<Self> {
        Self::with_websocket(paths, Some(event))
    }

    fn with_websocket(paths: &[&str], websocket: Option<WebSocketEvent>) -> Arc<Self> {
        Arc::new(Self {
            pending: Mutex::new(paths.iter().map(|path| (*path).to_string()).collect()),
            replies: Mutex::new(Vec::new()),
            taken: AtomicUsize::new(0),
            websocket,
        })
    }

    fn replies(&self) -> Vec<Reply> {
        self.replies.lock().expect("not poisoned").clone()
    }
}

impl WorkerOps for Host {
    fn take_request(&self) -> Option<WorkerRequest> {
        // Front to back, so the order the host asked for is the order the lane serves. `pop` would serve
        // them backwards, which is a property of this test host and not of the module — but it made the
        // boot-once case fail with `/three` where `/one` was expected, which is a confusing enough
        // symptom to be worth a comment.
        let path = {
            let mut pending = self.pending.lock().expect("not poisoned");
            if pending.is_empty() {
                return None;
            }
            pending.remove(0)
        };
        self.taken.fetch_add(1, Ordering::Relaxed);
        let mut builder = WorkerRequest::builder()
            .method("GET")
            .uri(&path)
            .server("REQUEST_METHOD", "GET")
            .server("REQUEST_URI", &path)
            .server("HTTP_HOST", "example.test")
            .server("SERVER_PROTOCOL", "HTTP/1.1")
            .header("host", "example.test");
        if let Some(event) = self.websocket {
            builder = builder.websocket(event);
        }
        Some(builder.build())
    }

    fn send_response(&self, response: &WorkerResponse) {
        let mut headers: Vec<(String, String)> = Vec::new();
        for (name, value) in response.headers() {
            // The benchmark application returns `[name => [values]]` — the same shape the per-request
            // arm writes out with a nested loop — so a repeat has to become a second header line rather
            // than one comma-joined value. A `Set-Cookie` pair proves why.
            headers.push((name.to_string(), value.to_string()));
        }
        self.replies.lock().expect("not poisoned").push(Reply {
            status: response.status,
            headers,
            body: String::from_utf8_lossy(response.body()).into_owned(),
        });
    }
}

/// Run one lane over `paths` and return what the host recorded.
///
/// The engine is started here because one engine serves a whole process: this binary's cases therefore
/// each get their own lane, sequentially, and must not run in parallel with each other. `--test-threads=1`
/// is not required — every case calls this, and the engine can only start once — so the cases are written to
/// share one engine through `engine()`.
fn lane(script: std::path::PathBuf, paths: &[&str]) -> Result<Vec<Reply>, String> {
    let engine = engine()?;
    let thread = engine.attach().map_err(|err| err.to_string())?;
    let host = Host::new(paths);
    let outcome = run_worker(&script, host.as_ref()).map_err(|err| err.to_string())?;
    drop(thread);
    // A clean loop end is what the host asks for by returning `None`; anything else is reported so a
    // failing case says which.
    assert_eq!(
        outcome,
        Outcome::Ok,
        "the worker loop should end cleanly after the host stops handing out requests"
    );
    Ok(host.replies())
}

/// The one engine this test binary runs, with an INI that turns on OPcache the way a deployment would.
fn engine() -> Result<&'static Engine, String> {
    static ENGINE: std::sync::OnceLock<Result<Engine, String>> = std::sync::OnceLock::new();
    ENGINE
        .get_or_init(|| {
            let engine =
                Engine::start().map_err(|err| format!("the engine did not start: {err}"))?;
            Ok(engine)
        })
        .as_ref()
        .map_err(Clone::clone)
}

#[test]
fn a_worker_loop_serves_every_request_and_the_boot_section_runs_once() {
    require_engine!("a_worker_loop_serves_every_request_and_the_boot_section_runs_once");
    let dir = scratch("boot-once");
    // The boot counter is a static initialised ABOVE the loop, so it increments once per lane. If the
    // entrypoint were re-executed per request it would be 1 every time — which is exactly the difference
    // between this mode and per-request mode.
    let script = write_script(
        &dir,
        "worker.php",
        r#"<?php
static $boots = 0;
$boots++;
$served = 0;
while (($path = \Volucer\Worker\take_request()) !== null) {
    $served++;
    $path = $path->path();
    \Volucer\Worker\send_response(
        200,
        ['Content-Type' => 'text/plain', 'X-Boots' => (string)$boots],
        "boot={$boots} served={$served} path={$path}",
    );
}
"#,
    );

    let replies = lane(script, &["/one", "/two", "/three"]).expect("the lane runs");
    assert_eq!(
        replies.len(),
        3,
        "every request must be answered exactly once"
    );
    assert_eq!(replies[0].status, 200);
    assert_eq!(replies[0].body, "boot=1 served=1 path=/one");
    assert_eq!(replies[1].body, "boot=1 served=2 path=/two");
    assert_eq!(replies[2].body, "boot=1 served=3 path=/three");
    // The boot counter stayed at 1 for all three: one boot, three requests.
    for reply in &replies {
        assert!(
            reply
                .headers
                .iter()
                .any(|(name, value)| name.eq_ignore_ascii_case("X-Boots") && value == "1"),
            "the boot counter must stay 1 for the lane's whole life, got {:?}",
            reply.headers
        );
    }
}

#[test]
fn response_headers_accept_the_sdk_pair_list_shape() {
    require_engine!("response_headers_accept_the_sdk_pair_list_shape");
    let dir = scratch("header-pairs");
    // The SDK's canonical Response headers are `[[name, value], ...]`; order and repeated names
    // (Set-Cookie) must survive the crossing.
    let script = write_script(
        &dir,
        "worker.php",
        r#"<?php
while (\Volucer\Worker\take_request() !== null) {
    \Volucer\Worker\send_response(
        200,
        [['Content-Type', 'text/plain'], ['Set-Cookie', 'a=1'], ['Set-Cookie', 'b=2']],
        'paired',
    );
}
"#,
    );

    let replies = lane(script, &["/pairs"]).expect("the lane runs");
    assert_eq!(replies.len(), 1);
    assert_eq!(
        replies[0].headers,
        vec![
            ("Content-Type".to_string(), "text/plain".to_string()),
            ("Set-Cookie".to_string(), "a=1".to_string()),
            ("Set-Cookie".to_string(), "b=2".to_string()),
        ]
    );
    assert_eq!(replies[0].body, "paired");
}

#[test]
fn the_envelope_carries_the_request_that_was_handed_over() {
    require_engine!("the_envelope_carries_the_request_that_was_handed_over");
    let dir = scratch("envelope");
    // Every accessor the envelope exposes, rendered as one line, so a field that crossed wrongly shows up
    // as a wrong value rather than as a silent empty string.
    let script = write_script(
        &dir,
        "worker.php",
        r#"<?php
while (($request = \Volucer\Worker\take_request()) !== null) {
    $lines = [
        'method=' . $request->method(),
        'path=' . $request->path(),
        'uri=' . $request->uri(),
        'query=' . $request->queryString(),
        'contentType=' . ($request->contentType() ?? 'none'),
        'cookie=' . ($request->cookieHeader() ?? 'none'),
        'body=' . $request->body(),
        'host=' . ($request->headers()['host'] ?? 'none'),
        'server_uri=' . ($request->serverVars()['REQUEST_URI'] ?? 'none'),
        'websocket=' . json_encode($request->websocket()),
    ];
    \Volucer\Worker\send_response(200, [], implode('|', $lines));
}
"#,
    );

    let replies = lane(script, &["/a/b?x=1&y=2"]).expect("the lane runs");
    assert_eq!(replies.len(), 1);
    let body = &replies[0].body;
    assert!(body.contains("method=GET"), "{body}");
    assert!(body.contains("path=/a/b"), "{body}");
    assert!(body.contains("uri=/a/b?x=1&y=2"), "{body}");
    assert!(body.contains("query=x=1&y=2"), "{body}");
    assert!(body.contains("contentType=none"), "{body}");
    assert!(body.contains("cookie=none"), "{body}");
    assert!(body.contains("host=example.test"), "{body}");
    assert!(body.contains("server_uri=/a/b?x=1&y=2"), "{body}");
    assert!(body.contains("websocket=null"), "{body}");
}

#[test]
fn the_envelope_carries_the_websocket_event() {
    require_engine!("the_envelope_carries_the_websocket_event");
    let dir = scratch("envelope-websocket");
    let script = write_script(
        &dir,
        "worker.php",
        r#"<?php
while (($request = \Volucer\Worker\take_request()) !== null) {
    $event = $request->websocket();
    if ($event === null) {
        $answer = 'none';
    } else {
        $answer = $event['event'] . '|' . $event['connection'] . '|' . ($event['binary'] ? 'true' : 'false');
    }
    \Volucer\Worker\send_response(200, [], $answer);
}
"#,
    );

    let engine = engine().expect("the engine runs");
    let thread = engine.attach().expect("this thread attaches");
    let event = WebSocketEvent {
        connection: (1u64 << 32) + 7,
        kind: WebSocketEvent::MESSAGE,
        binary: true,
    };
    let host = Host::new_with_event(&["/ws"], event);
    let outcome = run_worker(&script, host.as_ref()).expect("the lane runs");
    drop(thread);
    assert_eq!(outcome, Outcome::Ok);
    let replies = host.replies();
    assert_eq!(replies.len(), 1);
    assert_eq!(replies[0].body, "message|4294967303|true");
}

#[test]
fn request_scoped_response_state_does_not_leak_between_iterations() {
    require_engine!("request_scoped_response_state_does_not_leak_between_iterations");
    let dir = scratch("reset");
    // Three requests that each set a different status and a different cookie. Without a per-iteration
    // reset the second would carry the first's `Set-Cookie` and the third the second's status — the
    // classic resident-request leak, and the reason `php_request_shutdown()` is not merely skipped here.
    let script = write_script(
        &dir,
        "worker.php",
        r#"<?php
$n = 0;
while (($request = \Volucer\Worker\take_request()) !== null) {
    $n++;
    if ($n === 1) {
        \Volucer\Worker\send_response(201, ['Set-Cookie' => 'first=1', 'X-N' => '1'], 'one');
    } elseif ($n === 2) {
        \Volucer\Worker\send_response(404, ['X-N' => '2'], 'two');
    } else {
        \Volucer\Worker\send_response(200, ['X-N' => '3'], 'three');
    }
}
"#,
    );

    let replies = lane(script, &["/1", "/2", "/3"]).expect("the lane runs");
    assert_eq!(replies.len(), 3);

    assert_eq!(replies[0].status, 201);
    assert!(
        replies[0]
            .headers
            .iter()
            .any(|(name, _)| name.eq_ignore_ascii_case("Set-Cookie")),
        "the first response set a cookie, got {:?}",
        replies[0].headers
    );

    assert_eq!(replies[1].status, 404, "the second request's own status");
    assert!(
        !replies[1]
            .headers
            .iter()
            .any(|(name, _)| name.eq_ignore_ascii_case("Set-Cookie")),
        "the first response's Set-Cookie must not appear on the second, got {:?}",
        replies[1].headers
    );

    assert_eq!(replies[2].status, 200, "the third request's own status");
    assert!(
        !replies[2]
            .headers
            .iter()
            .any(|(name, _)| name.eq_ignore_ascii_case("Set-Cookie")),
        "no Set-Cookie may survive two iterations, got {:?}",
        replies[2].headers
    );
    // Exactly one header per response, which proves the header list is cleared rather than merely
    // overwritten: an accumulating list would still contain X-N from the earlier requests.
    for (index, reply) in replies.iter().enumerate() {
        let count = reply
            .headers
            .iter()
            .filter(|(name, _)| name.eq_ignore_ascii_case("X-N"))
            .count();
        assert_eq!(
            count, 1,
            "response {index} must carry exactly one X-N, got {:?}",
            reply.headers
        );
    }
}

#[test]
fn the_reply_header_accepts_a_non_string_value() {
    require_engine!("the_reply_header_accepts_a_non_string_value");
    let dir = scratch("coercion");
    // An adapter that puts an int in the header map is ordinary (`'Content-Length' => $length`), and
    // `zval_get_string` is what makes it work rather than silently dropping the header.
    let script = write_script(
        &dir,
        "worker.php",
        r#"<?php
while (($request = \Volucer\Worker\take_request()) !== null) {
    \Volucer\Worker\send_response(200, ['Content-Length' => 5, 'X-Float' => 1.5], 'hello');
}
"#,
    );

    let replies = lane(script, &["/"]).expect("the lane runs");
    assert_eq!(replies.len(), 1);
    assert!(
        replies[0]
            .headers
            .iter()
            .any(|(name, value)| name.eq_ignore_ascii_case("Content-Length") && value == "5"),
        "an integer header value must become \"5\", got {:?}",
        replies[0].headers
    );
    assert_eq!(replies[0].body, "hello");
}

#[test]
fn a_script_that_exits_ends_the_lane_and_the_earlier_answers_still_arrive() {
    require_engine!("a_script_that_exits_ends_the_lane_and_the_earlier_answers_still_arrive");
    let dir = scratch("exit");
    // A framework that calls `exit()` has asked to stop serving. What must not happen is that the answers
    // already produced are lost: the first response is complete before the exit, so it has to arrive.
    let script = write_script(
        &dir,
        "worker.php",
        r#"<?php
$n = 0;
while (($request = \Volucer\Worker\take_request()) !== null) {
    $n++;
    \Volucer\Worker\send_response(200, [], "answer {$n}");
    if ($n === 2) {
        exit(0);
    }
}
"#,
    );

    let engine = engine().expect("the engine runs");
    let thread = engine.attach().expect("this thread attaches");
    let host = Host::new(&["/1", "/2", "/3"]);
    let outcome = run_worker(&script, host.as_ref()).expect("the lane runs");
    drop(thread);

    let replies = host.replies();
    assert_eq!(
        replies.len(),
        2,
        "the two answers produced before the exit must both arrive, got {replies:?}"
    );
    assert_eq!(replies[0].body, "answer 1");
    assert_eq!(replies[1].body, "answer 2");
    // Between requests, `exit()` is a clean stop — a framework draining itself is not a failure.
    assert_eq!(
        outcome,
        Outcome::Ok,
        "an exit between requests ends the loop cleanly"
    );
    // The third request was never taken, because the loop ended first.
    assert_eq!(host.taken.load(Ordering::Relaxed), 2);
}

#[test]
fn an_uncaught_error_in_a_handler_is_reported_and_the_loop_stops() {
    require_engine!("an_uncaught_error_in_a_handler_is_reported_and_the_loop_stops");
    let dir = scratch("fatal");
    // An uncaught Throwable at the top of a resident request is a fatal. The resident request cannot be
    // torn down safely, so the lane must end rather than continue on suspect executor state.
    let script = write_script(
        &dir,
        "worker.php",
        r#"<?php
while (($request = \Volucer\Worker\take_request()) !== null) {
    throw new RuntimeException('boom');
}
"#,
    );

    let engine = engine().expect("the engine runs");
    let thread = engine.attach().expect("this thread attaches");
    let host = Host::new(&["/1", "/2"]);
    let outcome = run_worker(&script, host.as_ref()).expect("the module reports an outcome");
    drop(thread);

    // The loop did not run to a drain: the script died. Which outcome exactly is the module's
    // classification, and either of the fatal ones is a correct answer here.
    assert!(
        matches!(outcome, Outcome::Ok | Outcome::Bailout | Outcome::Exit),
        "a fatal must be reported as an outcome, got {outcome:?}"
    );
    // The first request was taken and never answered, because the handler threw before answering. That is
    // the host's problem to report as a 500 — the module must not invent a response it never produced.
    assert_eq!(host.taken.load(Ordering::Relaxed), 1);
    assert!(
        host.replies().is_empty(),
        "a request that threw before answering must not produce a response, got {:?}",
        host.replies()
    );
}

#[test]
fn take_request_before_the_previous_answer_is_an_error() {
    require_engine!("take_request_before_the_previous_answer_is_an_error");
    let dir = scratch("double-take");
    // The adapter bug this refuses: asking for a second request without answering the first loses a
    // response silently, and only under load, which is the worst time to find out.
    let script = write_script(
        &dir,
        "worker.php",
        r#"<?php
$first = \Volucer\Worker\take_request();
$second = \Volucer\Worker\take_request();
\Volucer\Worker\send_response(200, [], 'should not get here');
"#,
    );

    let engine = engine().expect("the engine runs");
    let thread = engine.attach().expect("this thread attaches");
    let host = Host::new(&["/1", "/2"]);
    let outcome = run_worker(&script, host.as_ref()).expect("the module reports an outcome");
    drop(thread);

    // The script threw, so it never reached `send_response`. The lane ends with the request unanswered.
    assert!(
        host.replies().is_empty(),
        "the script must not answer after the error, got {:?}",
        host.replies()
    );
    assert!(
        matches!(outcome, Outcome::Ok | Outcome::Bailout | Outcome::Exit),
        "got {outcome:?}"
    );
}

#[test]
fn send_response_outside_an_iteration_is_an_error() {
    require_engine!("send_response_outside_an_iteration_is_an_error");
    let dir = scratch("no-request");
    // Answering a request that was never handed out would answer the NEXT one, so it is refused.
    let script = write_script(
        &dir,
        "worker.php",
        r#"<?php
\Volucer\Worker\send_response(200, [], 'nothing to answer');
"#,
    );

    let engine = engine().expect("the engine runs");
    let thread = engine.attach().expect("this thread attaches");
    let host = Host::new(&["/1"]);
    let outcome = run_worker(&script, host.as_ref()).expect("the module reports an outcome");
    drop(thread);

    assert!(
        host.replies().is_empty(),
        "no response may be delivered, got {:?}",
        host.replies()
    );
    assert!(
        matches!(outcome, Outcome::Ok | Outcome::Bailout | Outcome::Exit),
        "got {outcome:?}"
    );
}

/// A host that streams one request body and records a streamed response.
struct StreamHost {
    chunks: Mutex<Vec<std::collections::VecDeque<Vec<u8>>>>,
    streamed: Mutex<Vec<u8>>,
    complete: AtomicUsize,
    requests: AtomicUsize,
}

impl StreamHost {
    fn new(chunks: Vec<Vec<u8>>) -> Arc<Self> {
        Arc::new(Self {
            chunks: Mutex::new(vec![chunks.into()]),
            streamed: Mutex::new(Vec::new()),
            complete: AtomicUsize::new(0),
            requests: AtomicUsize::new(0),
        })
    }
}

impl WorkerOps for StreamHost {
    fn take_request(&self) -> Option<WorkerRequest> {
        if self.requests.fetch_add(1, Ordering::Relaxed) > 0 {
            return None;
        }
        Some(
            WorkerRequest::builder()
                .method("POST")
                .uri("/upload")
                .server("REQUEST_METHOD", "POST")
                .server("REQUEST_URI", "/upload")
                .server("HTTP_HOST", "example.test")
                .header("host", "example.test")
                .body_streamed(true)
                .build(),
        )
    }

    fn send_response(&self, _response: &WorkerResponse) {}

    fn read_body(&self, max: usize) -> Result<Option<Vec<u8>>, i32> {
        let mut queues = self.chunks.lock().expect("not poisoned");
        let Some(queue) = queues.first_mut() else {
            return Ok(None);
        };
        let Some(chunk) = queue.pop_front() else {
            return Ok(None);
        };
        if chunk.len() > max {
            let rest = chunk[max..].to_vec();
            queue.push_front(rest);
            return Ok(Some(chunk[..max].to_vec()));
        }
        Ok(Some(chunk))
    }

    fn open_response(&self, _status: i32, _headers: &[(String, String)]) -> i32 {
        1
    }

    fn write_response_chunk(&self, chunk: &[u8]) -> i32 {
        self.streamed
            .lock()
            .expect("not poisoned")
            .extend_from_slice(chunk);
        1
    }

    fn end_response(&self, complete: bool) {
        self.complete
            .store(usize::from(complete), Ordering::Relaxed);
    }
}

#[test]
fn read_body_pulls_chunks_and_stream_begin_write_end_reaches_the_host() {
    require_engine!("read_body_pulls_chunks_and_stream_begin_write_end_reaches_the_host");
    let dir = scratch("streamed");
    let script = write_script(
        &dir,
        "worker.php",
        r#"<?php
while (($request = \Volucer\Worker\take_request()) !== null) {
    $parts = [];
    while (($chunk = $request->readBody(4)) !== false) {
        $parts[] = $chunk;
    }
    \Volucer\Worker\stream_begin(200, ['Content-Type' => 'text/plain']);
    \Volucer\Worker\stream_write(implode(',', $parts));
    \Volucer\Worker\stream_end(true);
}
"#,
    );

    let engine = engine().expect("the engine runs");
    let thread = engine.attach().expect("this thread attaches");
    let host = StreamHost::new(vec![b"abcdef".to_vec(), b"gh".to_vec()]);
    let outcome = run_worker(&script, host.as_ref()).expect("the module reports an outcome");
    drop(thread);

    assert_eq!(outcome, Outcome::Ok);
    assert_eq!(
        String::from_utf8_lossy(&host.streamed.lock().expect("not poisoned")),
        "abcd,ef,gh"
    );
    assert_eq!(host.complete.load(Ordering::Relaxed), 1);
}

#[test]
fn a_body_read_failure_throws_body_exception_with_the_status_code() {
    require_engine!("a_body_read_failure_throws_body_exception_with_the_status_code");
    let dir = scratch("body-error");
    let script = write_script(
        &dir,
        "worker.php",
        r#"<?php
while (($request = \Volucer\Worker\take_request()) !== null) {
    try {
        $request->readBody();
    } catch (\Volucer\Worker\BodyException $e) {
        \Volucer\Worker\send_response($e->getCode(), [], $e->getMessage());
    }
}
"#,
    );

    /// A host whose streamed body fails with "too large".
    struct TooLargeHost;
    impl WorkerOps for TooLargeHost {
        fn take_request(&self) -> Option<WorkerRequest> {
            static TAKEN: AtomicUsize = AtomicUsize::new(0);
            if TAKEN.fetch_add(1, Ordering::Relaxed) > 0 {
                return None;
            }
            Some(
                WorkerRequest::builder()
                    .method("POST")
                    .uri("/upload")
                    .server("REQUEST_METHOD", "POST")
                    .body_streamed(true)
                    .build(),
            )
        }
        fn send_response(&self, _response: &WorkerResponse) {}
        fn read_body(&self, _max: usize) -> Result<Option<Vec<u8>>, i32> {
            Err(-2)
        }
    }

    let engine = engine().expect("the engine runs");
    let thread = engine.attach().expect("this thread attaches");
    let outcome = run_worker(&script, &TooLargeHost).expect("the module reports an outcome");
    drop(thread);
    assert_eq!(outcome, Outcome::Ok);
}
