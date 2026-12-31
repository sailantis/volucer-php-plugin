//! Behaviour that only a real engine can prove.
//!
//! These tests need a PHP SDK: build with `PHP_SDK_PATH` set, or they report that the engine is
//! missing and return. They are deliberately not `#[ignore]`d — an ignored test is invisible, while
//! this one says *why* it did nothing, and `LINKED` makes that a build-time fact rather than a
//! run-time guess.
//!
//! Everything here is a case the shim exists for. If a test in this file fails, the shim is wrong;
//! if one is deleted, the behaviour it covers is unguarded.
//!
//! # One engine for the whole test binary
//!
//! The engine is started once and shared rather than started and stopped per test. That is not just
//! a convenience: it is the production model (one engine per process, many requests over its life),
//! and repeatedly tearing PHP's process-global state down and back up on Windows was measured to
//! corrupt the heap once several tests had run in one process. Sharing the engine also makes the
//! suite meaningfully faster.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use volucer_php_ffi::{
    execute_attached_streaming, require_engine_or_skip, BodySource, Engine, Error, Outcome,
    Request, Response, LINKED,
};

/// The process-wide engine, started by the first test that needs it and never stopped.
///
/// `OnceLock` is what makes "started exactly once, by exactly one thread" true even though the test
/// harness runs these in parallel. Nothing here calls `Engine::stop`: the process is about to exit,
/// and tearing the engine down while another test is mid-request is the very race being avoided.
///
/// **A non-thread-safe engine must be started by the thread that will serve, and that is never a
/// test thread here.** A `#[test]` runs on a transient libtest thread, so an engine started from one
/// would refuse the owner thread's attach — see [`serial_execute`]. Every NTS path therefore reaches
/// the engine through the owner, which starts it.
fn engine() -> &'static Engine {
    static ENGINE: OnceLock<Engine> = OnceLock::new();
    ENGINE.get_or_init(|| Engine::start().expect("engine starts"))
}

/// Whether the linked engine can serve more than one thread.
///
/// **This decides how every case in this file reaches the interpreter**, and it is not a test-only
/// distinction: a non-thread-safe engine has one executor and one set of SAPI globals, so exactly
/// one thread may ever attach.
///
/// Read from the *build*, not from a started engine, because the answer is needed before deciding
/// which thread starts it.
fn engine_is_thread_safe() -> bool {
    LINKED && Engine::is_thread_safe()
}

/// The engine, started on the thread that calls this.
///
/// Used only by the owner thread: `Engine::start` records the calling thread as the owner and that
/// thread must stay alive for the engine's life, so calling this from a test thread would produce an
/// engine no one can use on an NTS build.
fn start_on_this_thread() -> Engine {
    Engine::start().expect("engine starts")
}

/// One request's owned form, for the serialised path.
///
/// `Request` borrows the caller's strings and body; a job handed to the owner thread has to outlive
/// the caller's stack frame, so it is copied into owned storage and rebuilt on the far side.
struct OwnedRequest {
    method: String,
    uri: String,
    query_string: String,
    content_type: Option<String>,
    cookie: Option<String>,
    body: Vec<u8>,
    server: Vec<(String, String)>,
    timeout: Option<u64>,
}

impl OwnedRequest {
    fn from(request: &Request<'_>) -> Self {
        OwnedRequest {
            method: request.method.to_string(),
            uri: request.uri.to_string(),
            query_string: request.query_string.to_string(),
            content_type: request.content_type.map(str::to_string),
            cookie: request.cookie.map(str::to_string),
            body: request.body.to_vec(),
            server: request
                .server
                .iter()
                .map(|(name, value)| ((*name).to_string(), (*value).to_string()))
                .collect(),
            timeout: request.timeout,
        }
    }

    /// Rebuild a borrowed request that lives as long as this value.
    fn view(&self) -> Request<'_> {
        Request {
            method: &self.method,
            uri: &self.uri,
            query_string: &self.query_string,
            content_type: self.content_type.as_deref(),
            cookie: self.cookie.as_deref(),
            body: &self.body,
            server: self
                .server
                .iter()
                .map(|(name, value)| (name.as_str(), value.as_str()))
                .collect(),
            timeout: self.timeout,
        }
    }
}

/// A job for the single owner thread of a non-thread-safe engine.
enum SerialJob {
    Execute {
        script: PathBuf,
        request: OwnedRequest,
        reply: std::sync::mpsc::Sender<Result<Response, Error>>,
    },
}

/// The owner thread's handle, published so a test can try to attach from another thread.
///
/// **Only an NTS build uses this.** On a ZTS build `engine()` is the handle source, because any
/// thread may attach. On NTS the engine belongs to one thread, so a test that wants to prove the
/// refusal has to ask the *same* engine — and calling `engine()` from the probe thread would try to
/// start a second engine rather than attach to the first.
fn owner_handle() -> Option<volucer_php_ffi::Handle> {
    OWNER_HANDLE.get().copied()
}

/// Record the owner thread's handle, once the engine is running.
fn publish_owner_handle(handle: volucer_php_ffi::Handle) {
    let _ = OWNER_HANDLE.set(handle);
}

/// One slot for both sides of [`owner_handle`].
static OWNER_HANDLE: OnceLock<volucer_php_ffi::Handle> = OnceLock::new();

/// Run one request on whichever path this build's engine allows.
///
/// The single place that answers "attach here, or hand it to the owner thread", so a test states
/// what it is proving rather than which threading model it happens to be built for.
fn execute_on_engine(script: &Path, request: &Request<'_>) -> Result<Response, Error> {
    if engine_is_thread_safe() {
        let thread = engine().attach()?;
        thread.execute(script, request)
    } else {
        serial_execute(script, request)
    }
}

/// Send one request to the engine's single owner thread and wait for the answer.
///
/// **Why this exists.** A `#[test]` runs on a fresh libtest thread, and an NTS engine permits exactly
/// one attached thread — the one that started it. That thread cannot be a test's, because the test
/// returns and the thread is reused or destroyed. So a non-thread-safe build parks one dedicated
/// owner thread for the life of the process and every request is funnelled through it, which is the
/// same shape a real NTS host has: one process, one interpreter, one thread, requests in sequence.
fn serial_execute(script: &Path, request: &Request<'_>) -> Result<Response, Error> {
    use std::sync::mpsc::{channel, Sender};

    static JOBS: OnceLock<Sender<SerialJob>> = OnceLock::new();
    let jobs = JOBS.get_or_init(|| {
        let (sender, receiver) = channel::<SerialJob>();
        // The engine is started *on the owner thread*, so that thread is its owner. It then
        // attaches once and serves every job in order — the production shape, not a test shortcut.
        // A failure is reported through the channel per job, so one bad start does not wedge the
        // static with a send-only sender and a dead thread.
        std::thread::Builder::new()
            .name("engine-owner".to_string())
            .spawn(move || {
                let engine = start_on_this_thread();
                // Published so a test can try to attach from another thread and see the refusal.
                publish_owner_handle(engine.handle());
                let thread = match engine.attach() {
                    Ok(thread) => thread,
                    Err(err) => {
                        for job in receiver {
                            let SerialJob::Execute { reply, .. } = job;
                            let _ = reply.send(Err(Error::Startup(err.to_string())));
                        }
                        return;
                    }
                };
                for job in receiver {
                    let SerialJob::Execute {
                        script,
                        request,
                        reply,
                    } = job;
                    let _ = reply.send(thread.execute(&script, &request.view()));
                }
            })
            .expect("spawn the engine owner thread");
        sender
    });

    let (reply, answer) = channel();
    jobs.send(SerialJob::Execute {
        script: script.to_path_buf(),
        request: OwnedRequest::from(request),
        reply,
    })
    .expect("the owner thread is alive");
    answer.recv().expect("the owner thread answers")
}

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("volucer-php-ffi-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create scratch dir");
    dir
}

fn write(dir: &Path, name: &str, body: &str) -> PathBuf {
    let path = dir.join(name);
    std::fs::write(&path, body).expect("write script");
    path
}

fn get(script: &Path) -> Request<'_> {
    let _ = script;
    Request {
        method: "GET",
        uri: "/index.php",
        query_string: "",
        content_type: None,
        cookie: None,
        body: b"",
        server: vec![
            ("REQUEST_METHOD", "GET"),
            ("SCRIPT_NAME", "/index.php"),
            ("SERVER_PROTOCOL", "HTTP/1.1"),
        ],
        timeout: None,
    }
}

/// Run one script against the shared engine.
fn run(name: &str, source: &str) -> Option<Response> {
    if !LINKED {
        assert!(
            matches!(Engine::start(), Err(Error::NoEngine)),
            "a build without PHP must report NoEngine rather than claiming to work"
        );
        // The assertion above is the stub contract; this is the *run*, and a job that requires an
        // engine must not treat its absence as a pass.
        require_engine_or_skip("this build was made without PHP_SDK_PATH");
        return None;
    }

    let script = write(&scratch(name), "index.php", source);
    let request = get(&script);
    Some(execute_on_engine(&script, &request).expect("request runs"))
}

#[test]
fn runs_a_script_and_captures_output_headers_and_status() {
    let Some(response) = run(
        "basic",
        r#"<?php
header('X-Test: yes');
header('Content-Type: text/plain');
echo "hello";
"#,
    ) else {
        return;
    };

    assert_eq!(response.outcome, Outcome::Ok);
    assert_eq!(response.status, 200);
    assert_eq!(response.body, b"hello");
    assert_eq!(response.header("X-Test"), Some("yes"));
    // PHP itself appends the default charset to an explicit text/* Content-Type
    // (main/SAPI.c, sapi_apply_default_charset), so this is what a real SAPI sends rather than an
    // artefact of the capture path.
    assert_eq!(
        response.header("Content-Type"),
        Some("text/plain;charset=UTF-8")
    );
}

#[test]
fn preserves_repeated_headers() {
    // Two Set-Cookie lines are legal and must not be collapsed: collapsing them loses a cookie.
    let Some(response) = run(
        "repeated",
        r#"<?php
setcookie('a', '1');
setcookie('b', '2');
echo "ok";
"#,
    ) else {
        return;
    };

    let cookies: Vec<&str> = response
        .headers
        .iter()
        .filter(|(name, _)| name.eq_ignore_ascii_case("set-cookie"))
        .map(|(_, value)| value.as_str())
        .collect();
    assert_eq!(cookies.len(), 2, "both cookies must survive: {cookies:?}");
}

#[test]
fn output_buffers_are_flushed_before_capture() {
    // `ob_start(); echo ...;` leaves the content in a userland buffer at script end. Capturing
    // before flushing it returns an empty body — the bug this asserts against.
    let Some(response) = run(
        "ob",
        r#"<?php
ob_start();
echo "buffered";
"#,
    ) else {
        return;
    };

    assert_eq!(response.body, b"buffered");
}

#[test]
fn shutdown_functions_run_before_capture() {
    let Some(response) = run(
        "shutdown",
        r#"<?php
register_shutdown_function(function () { echo "-shutdown"; });
echo "body";
"#,
    ) else {
        return;
    };

    assert_eq!(response.body, b"body-shutdown");
}

#[test]
fn exit_is_reported_as_exit_and_keeps_the_status() {
    let Some(response) = run(
        "exit",
        r#"<?php
http_response_code(204);
echo "partial";
exit;
echo "never";
"#,
    ) else {
        return;
    };

    assert_eq!(response.outcome, Outcome::Exit, "exit() is not an error");
    assert!(response.outcome.body_is_trustworthy());
    assert_eq!(
        response.status, 204,
        "exit() keeps the status the script set"
    );
    assert_eq!(response.body, b"partial");
}

#[test]
fn an_exit_from_a_frameless_callback_is_still_an_exit() {
    // A set_exception_handler() that renders a page and exits runs with no calling frame, so the
    // engine bails out rather than unwinding. It must still be an exit, not a 500.
    let Some(response) = run(
        "frameless-exit",
        r#"<?php
set_exception_handler(function ($e) {
    http_response_code(500);
    echo "handled: ", $e->getMessage();
    exit;
});
throw new RuntimeException("boom");
"#,
    ) else {
        return;
    };

    assert_eq!(
        response.outcome,
        Outcome::Exit,
        "a handled exception that exits is an exit, not {:?}",
        response.outcome
    );
    assert_eq!(response.status, 500);
    assert_eq!(response.body, b"handled: boom");
}

#[test]
fn uncaught_error_is_a_500_not_a_200() {
    // An uncaught Throwable is reported with E_DONT_BAIL, so the engine returns normally and only
    // PG(last_error_type) reveals it. Without that check this came back as 200 OK.
    let Some(response) = run(
        "uncaught",
        r#"<?php
echo "before";
undefined_function_that_does_not_exist();
"#,
    ) else {
        return;
    };

    assert_eq!(response.status, 500);
    assert!(response.had_fatal);
}

#[test]
fn parse_error_is_a_500() {
    let Some(response) = run("parse", "<?php this is not php") else {
        return;
    };
    assert_eq!(response.status, 500);
}

#[test]
fn a_framework_can_set_its_own_error_status_before_the_fatal() {
    // A framework's error handler legitimately sets 503 and then lets the fatal happen. The status
    // must survive, which is why the fatal path only overrides a default 200.
    let Some(response) = run(
        "custom-status",
        r#"<?php
http_response_code(503);
throw new RuntimeException("boom");
"#,
    ) else {
        return;
    };

    assert_eq!(response.status, 503);
}

#[test]
fn request_data_reaches_php() {
    if !LINKED {
        require_engine_or_skip("this build was made without PHP_SDK_PATH");
        return;
    }

    // Note the thread this runs on: the test harness's, not the one that started the engine.
    //
    // That distinction hid a real bug for a while. A startup defect used to corrupt
    // `SG(known_post_content_types)` on the *engine-start* thread only, so a content-typed request
    // aborted the process there while this exact request — same method, same content type, same body —
    // passed here. `crates/volucer-php-module/tests/stop.rs` is the case that runs on the starting
    // thread, and is where that failure is observable.
    let script = write(
        &scratch("request-data"),
        "index.php",
        r#"<?php
echo json_encode([
    'method' => $_SERVER['REQUEST_METHOD'] ?? null,
    'custom' => $_SERVER['X_CUSTOM'] ?? null,
    'query'  => $_GET['a'] ?? null,
    'cookie' => $_COOKIE['session'] ?? null,
    'post'   => $_POST['field'] ?? null,
    'input'  => file_get_contents('php://input'),
]);
"#,
    );

    let request = Request {
        method: "POST",
        uri: "/index.php",
        query_string: "a=1",
        content_type: Some("application/x-www-form-urlencoded"),
        cookie: Some("session=abc123"),
        body: b"field=value",
        server: vec![("REQUEST_METHOD", "POST"), ("X_CUSTOM", "custom-value")],
        timeout: None,
    };
    let response = if engine_is_thread_safe() {
        let thread = engine().attach().expect("thread attaches");
        thread.execute(&script, &request).expect("request runs")
    } else {
        serial_execute(&script, &request).expect("request runs")
    };
    let body = String::from_utf8_lossy(&response.body).into_owned();

    assert!(body.contains(r#""method":"POST""#), "method: {body}");
    assert!(
        body.contains(r#""custom":"custom-value""#),
        "server var: {body}"
    );
    assert!(body.contains(r#""query":"1""#), "query: {body}");
    assert!(body.contains(r#""cookie":"abc123""#), "cookie: {body}");
    assert!(body.contains(r#""post":"value""#), "post: {body}");
    assert!(
        body.contains(r#""input":"field=value""#),
        "php://input: {body}"
    );
}

#[test]
fn a_request_on_one_thread_does_not_see_another_threads_state() {
    // The point of ZTS. Each thread sets a global, waits long enough for the others to interleave,
    // and reads it back; a shared executor would show another thread's value.
    if !LINKED {
        require_engine_or_skip("this build was made without PHP_SDK_PATH");
        return;
    }
    // **ZTS only.** The property is per-thread executor isolation, which a non-thread-safe engine
    // does not have by definition — there is one executor, and that is the whole point of the other
    // build. Returning rather than asserting because the case is legitimately unreachable on NTS,
    // and a test that fails for "this build is the other one" teaches nothing.
    if !engine_is_thread_safe() {
        return;
    }

    let script = write(
        &scratch("threads"),
        "index.php",
        r#"<?php
$id = $_SERVER['WORKER_ID'];
$GLOBALS['who'] = $id;
usleep(5000);
echo $GLOBALS['who'];
"#,
    );

    let handle = engine().handle();
    let results: Vec<String> = std::thread::scope(|scope| {
        let script = &script;
        let handles: Vec<_> = (0..4u32)
            .map(|id| {
                scope.spawn(move || {
                    let thread = handle.attach().expect("attach");
                    let id_string = id.to_string();
                    let request = Request {
                        method: "GET",
                        uri: "/index.php",
                        query_string: "",
                        content_type: None,
                        cookie: None,
                        body: b"",
                        server: vec![("WORKER_ID", id_string.as_str())],
                        timeout: None,
                    };
                    let response = thread.execute(script, &request).expect("request runs");
                    String::from_utf8_lossy(&response.body).into_owned()
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|h| h.join().expect("thread"))
            .collect()
    });

    let mut sorted = results.clone();
    sorted.sort();
    assert_eq!(
        sorted,
        vec!["0", "1", "2", "3"],
        "each thread saw its own state: {results:?}"
    );
}

#[test]
fn a_timeout_becomes_a_500_and_is_not_mistaken_for_a_bailout() {
    if !LINKED {
        require_engine_or_skip("this build was made without PHP_SDK_PATH");
        return;
    }

    let script = write(
        &scratch("timeout"),
        "index.php",
        r#"<?php
echo "started";
while (true) { }
"#,
    );

    let request = Request {
        method: "GET",
        uri: "/index.php",
        query_string: "",
        content_type: None,
        cookie: None,
        body: b"",
        server: vec![],
        timeout: Some(1),
    };
    let response = execute_on_engine(&script, &request).expect("request runs");

    assert_eq!(response.status, 500);
    assert_eq!(
        response.outcome,
        Outcome::Timeout,
        "a timeout is delivered as an error page, not discarded as a truncated body"
    );
    // The body of a timeout IS legitimate: it carries the fatal message and whatever was printed.
    assert!(response.outcome.body_is_trustworthy());
}

#[test]
fn a_thread_serves_another_request_afterwards() {
    // A timeout and a bootstrap error both leave the executor in an unusual state. The next request
    // on a thread must still work, which is what makes a recycled worker safe.
    let Some(first) = run("recover-first", r#"<?php echo "one";"#) else {
        return;
    };
    let Some(second) = run("recover-second", r#"<?php echo "two";"#) else {
        return;
    };

    assert_eq!(first.body, b"one");
    assert_eq!(second.body, b"two");
}

/// **A deadline fires even while other requests are running.**
///
/// This is the macOS defect, pinned. PHP's timeout is `setitimer` on Darwin — process-wide, not
/// per-thread as on Linux — and `main.c`'s `OnUpdateTimeout` (`max_execution_time`'s INI handler)
/// calls `zend_unset_timeout()`, as does `php_request_shutdown()`. So on macOS a request without a
/// deadline that *finishes* beside this one cancels its timer, and the loop below runs for ever.
///
/// Measured before the fix: this exact script, under a one-second deadline, ran for seventeen
/// minutes at 99.8% CPU while the suite was running. It passed when run alone, which is why an
/// ordinary green run could not see it. The `assert!(elapsed < 30)` is what turns "it finished"
/// into "it finished because the deadline fired" — a hang is not a test failure, it is a CI job
/// that never ends, and the two should not be confusable.
#[test]
fn a_deadline_fires_while_other_requests_are_running() {
    if !LINKED {
        require_engine_or_skip("this build was made without PHP_SDK_PATH");
        return;
    }
    // **ZTS only, by construction.** The property under test is that a deadline armed on one *lane*
    // is not disarmed by a neighbour finishing on another — the macOS `setitimer` defect. A
    // non-thread-safe engine has no second lane to be interfered with, so there is nothing here to
    // prove on one; its deadline is a plain `zend_set_timeout` covered by the timeout cases above.
    if !engine_is_thread_safe() {
        return;
    }

    let script = write(
        &scratch("deadline-under-load"),
        "index.php",
        r#"<?php
echo "started";
while (true) { }
"#,
    );

    // The neighbours are what the defect needs: requests with no deadline, finishing while this
    // one is still running. **One directory per neighbour, created before the threads start**, because
    // `scratch()` removes and recreates its directory and two concurrent calls delete each other's
    // scripts — measured on both Windows and Linux as `write script: NotFound` inside a neighbour,
    // which the harness reports as this test's failure rather than as the setup race it is.
    let started = std::time::Instant::now();
    let neighbour_dirs: Vec<PathBuf> = (0..3)
        .map(|index| scratch(&format!("deadline-under-load-neighbour-{index}")))
        .collect();
    std::thread::scope(|scope| {
        for (neighbour, dir) in neighbour_dirs.into_iter().enumerate() {
            let source = format!(r#"<?php echo "neighbour {neighbour}";"#);
            scope.spawn(move || {
                let path = write(&dir, "index.php", &source);
                for _ in 0..20 {
                    let thread = engine().attach().expect("neighbour attaches");
                    let response = thread.execute(&path, &get(&path)).expect("neighbour runs");
                    assert_eq!(
                        response.status, 200,
                        "a neighbour without a deadline must not be given this request's timeout"
                    );
                }
            });
        }

        let mut request = get(&script);
        request.timeout = Some(1);
        let thread = engine().attach().expect("thread attaches");
        let response = thread.execute(&script, &request).expect("request runs");
        assert_eq!(response.status, 500);
        assert_eq!(
            response.outcome,
            Outcome::Timeout,
            "the deadline must fire on the request that armed it, even under load"
        );
    });

    let elapsed = started.elapsed();
    assert!(
        elapsed < std::time::Duration::from_secs(30),
        "the deadline took {elapsed:?}; a process-wide timer that another request disarmed is the \
         only way this request finishes this slowly"
    );
}

/// **A deadline must not be delivered to a thread that did not arm it.**
///
/// The other half of the same macOS defect. `setitimer` is process-wide and `zend_timeout_handler()`
/// bails out of whatever that thread is executing, so the signal can land on an innocent neighbour.
/// Measured before the fix, with this shape of test: a neighbour's request came back 500 carrying
/// *this* request's "Maximum execution time of 1 second exceeded".
///
/// **The neighbours sleep for longer than the owner's deadline on purpose.** That is what makes the
/// delivery deterministic rather than a race: the signal is raised while every neighbour is inside
/// PHP, in `usleep()`, so a mis-delivered interrupt is seen on the very next opcode boundary. An
/// earlier version of this test had the neighbours finish quickly, and it passed even with the
/// process-wide timer restored — the signal simply arrived when no neighbour was in the interpreter
/// to receive it. A test that only fails sometimes is not a guard.
#[test]
fn a_timeout_is_delivered_only_to_the_request_that_armed_it() {
    if !LINKED {
        require_engine_or_skip("this build was made without PHP_SDK_PATH");
        return;
    }
    // ZTS only: the defect is a process-wide timer delivering one lane's timeout to another lane.
    if !engine_is_thread_safe() {
        return;
    }

    let slow = write(
        &scratch("timeout-owner"),
        "index.php",
        r#"<?php
echo "the deadlined request";
while (true) { }
"#,
    );

    let (owner, neighbours) = std::thread::scope(|scope| {
        let owner = scope.spawn(|| {
            let mut request = get(&slow);
            request.timeout = Some(1);
            let thread = engine().attach().expect("owner attaches");
            thread.execute(&slow, &request).expect("owner runs")
        });

        // **One directory per neighbour, created before the threads start.** `scratch()` removes and
        // recreates its directory, so four neighbours calling it concurrently delete each other's
        // scripts — measured on Linux as `write script: NotFound` inside a neighbour, which the
        // assertion then reported as this test's failure rather than as the setup race it was.
        let neighbour_dirs: Vec<PathBuf> = (0..4)
            .map(|index| scratch(&format!("timeout-neighbour-{index}")))
            .collect();
        let neighbours: Vec<Response> = neighbour_dirs
            .into_iter()
            .enumerate()
            .map(|(index, dir)| {
                scope.spawn(move || {
                    // 2 s inside the interpreter, so the owner's 1 s deadline is guaranteed to be
                    // raised while this thread is executing PHP.
                    let source = format!(r#"<?php usleep(2000000); echo "neighbour {index}";"#);
                    let path = write(&dir, "index.php", &source);
                    let thread = engine().attach().expect("neighbour attaches");
                    thread.execute(&path, &get(&path)).expect("neighbour runs")
                })
            })
            .collect::<Vec<_>>()
            .into_iter()
            .map(|handle| handle.join().expect("neighbour joins"))
            .collect();

        (owner.join().expect("owner joins"), neighbours)
    });

    assert_eq!(
        owner.outcome,
        Outcome::Timeout,
        "the deadlined request must report its own timeout"
    );
    for (index, response) in neighbours.iter().enumerate() {
        assert_eq!(
            response.status,
            200,
            "neighbour {index} was given the owner's fatal: {}",
            String::from_utf8_lossy(&response.body)
        );
        assert_eq!(
            response.outcome,
            Outcome::Ok,
            "neighbour {index} must not be told it timed out; it has no deadline"
        );
    }
}

#[test]
fn a_second_thread_is_refused_by_a_non_thread_safe_engine() {
    // **The rule this whole build exists to make checkable.** Without it, `ZEND_TLS` collapsing to
    // plain `static` means a second attach silently shares one executor, one output buffer and one
    // set of SAPI globals — responses that are occasionally another request's body, only under load.
    // Verified by assertion rather than by documentation: the engine must *refuse*, and refuse with a
    // code a host can act on.
    if !LINKED {
        require_engine_or_skip("this build was made without PHP_SDK_PATH");
        return;
    }
    if engine_is_thread_safe() {
        // The mirror image: a ZTS engine must accept a second thread, or this guard would be
        // hiding a refusal that belongs only to the other build.
        let script = write(
            &scratch("zts-second-thread"),
            "index.php",
            "<?php echo 'ok';",
        );
        let other = std::thread::spawn({
            let script = script.clone();
            move || {
                let thread = engine()
                    .attach()
                    .expect("a ZTS engine accepts a second lane");
                thread.execute(&script, &get(&script)).map(|r| r.status)
            }
        });
        let _ = execute_on_engine(&script, &get(&script)).expect("the owner runs too");
        assert_eq!(
            other.join().expect("joins").expect("second lane runs"),
            200,
            "a ZTS engine must serve two lanes"
        );
        return;
    }

    // Make sure the engine exists, and exists on the thread that owns it.
    let script = write(
        &scratch("nts-second-thread"),
        "index.php",
        "<?php echo 'ok';",
    );
    let _ = execute_on_engine(&script, &get(&script)).expect("the owner runs");
    let handle = owner_handle().expect("the owner thread published its handle");

    // A different thread must be refused: this engine has one interpreter and this thread does not
    // own it.
    let (outcome, message) = std::thread::spawn(move || match handle.attach() {
        Ok(_) => (true, String::new()),
        Err(err) => (false, err.to_string()),
    })
    .join()
    .expect("the probe thread joins");

    assert!(
        !outcome,
        "a non-thread-safe engine must refuse a second thread, not share its executor with it"
    );
    assert!(
        message.contains("not thread safe"),
        "the refusal must name the reason so a host can act on it, got {message:?}"
    );
}

#[test]
fn a_second_engine_is_refused() {
    if !LINKED {
        require_engine_or_skip("this build was made without PHP_SDK_PATH");
        return;
    }
    // Force the shared engine to exist first, so this is the real check rather than a race with
    // another test's one-time initialisation.
    //
    // **Through a request, not through `engine()`.** On an NTS build `engine()` would start the
    // engine on *this* test thread, which then becomes the only thread that may ever attach — every
    // later test in the binary would fail with `ThreadTaken`. A request goes through the owner
    // thread, which is where an NTS engine must live.
    let script = write(&scratch("second-engine"), "index.php", "<?php echo 'ok';");
    let _ = execute_on_engine(&script, &get(&script)).expect("the shared engine is running");
    let second = Engine::start();
    assert!(
        matches!(second, Err(Error::Startup(_)) | Err(Error::AlreadyStarted)),
        "one engine per process, got {second:?}"
    );
}

#[test]
fn the_engine_reports_its_identity() {
    if !LINKED {
        require_engine_or_skip("this build was made without PHP_SDK_PATH");
        return;
    }
    assert!(
        Engine::version().starts_with("8."),
        "version is a real PHP version: {}",
        Engine::version()
    );
    assert!(
        Engine::module_api() > 20_000_000,
        "a real module API number: {}",
        Engine::module_api()
    );
}

/// The SAPI name and the OPcache state a host gets with no ini of its own.
///
/// **The name is `fastcgi`, and that is a requirement rather than a label.** OPcache on PHP 8.3
/// and 8.4 has an allowlist of SAPI names (`accel_find_sapi()` in `ext/opcache/ZendAccelerator.c`)
/// and compares `sapi_module.name` with `strcmp`; a name outside it leaves OPcache loaded but
/// never started -- `opcache_get_status()` false and every request recompiling its script.
/// Measured: with `volucer` the engine reported "Opcode Caching is only supported in Apache, FPM,
/// FastCGI, ...", with `fastcgi` the accelerator starts.
///
/// **The accelerator has to come from the shim, not from the host.** On 8.3/8.4 OPcache is built
/// as a shared extension (`ext/opcache/config.m4`), so `opcache_get_status()` does not exist
/// unless something loaded `opcache.so`; this asserts that starting an engine with no ini at all
/// still has it. On 8.5 OPcache is builtin, so the function exists regardless -- and the shim must
/// not add a `zend_extension` line for it, or PHP prints a "Cannot load" warning into the log.
#[test]
fn the_engine_is_a_fastcgi_sapi_with_opcache_available_without_any_host_ini() {
    let Some(response) = run(
        "sapi-and-opcache",
        r#"<?php
$status = function_exists('opcache_get_status') ? opcache_get_status(false) : null;
echo json_encode([
    'sapi' => PHP_SAPI,
    'name' => php_sapi_name(),
    'opcache' => is_array($status) && ($status['opcache_enabled'] ?? false),
    'enable_cli' => ini_get('opcache.enable_cli'),
]);
"#,
    ) else {
        return;
    };

    assert_eq!(response.outcome, Outcome::Ok, "{}", response.log);
    let body = String::from_utf8_lossy(&response.body);
    let value: serde_json::Value = serde_json::from_str(&body).expect("json");
    assert_eq!(
        value["sapi"], "fastcgi",
        "PHP_SAPI must be a name OPcache's SAPI allowlist accepts: {body}"
    );
    assert_eq!(value["name"], "fastcgi", "php_sapi_name: {body}");
    assert_eq!(
        value["opcache"], true,
        "the engine must have a started OPcache with no host ini: {body}; php log: {}",
        response.log
    );
    assert_eq!(
        value["enable_cli"], "1",
        "the shim seeds opcache.enable_cli: {body}"
    );
    assert!(
        !response.log.contains("Cannot load"),
        "the shim must not load OPcache twice: {}",
        response.log
    );
}

/// SQLite's process-wide allocator mutex is switched off at engine startup.
///
/// **Why this matters on ZTS, measured.** `pdo_sqlite` runs on an SQLite built with its stock
/// `SQLITE_DEFAULT_MEMSTATUS=1`, so every `sqlite3_malloc()`/`sqlite3_free()` takes
/// `SQLITE_MUTEX_STATIC_MEM` to update the memory statistics. Under php-fpm or the NTS prefork arm
/// each worker is a process and that mutex is never contended; in this process every lane shares it.
/// Measured on a SQLite-backed page, 12 lanes: 7,554 rps with the statistics on (the shim's first
/// build never turned them off), 12,200 with them off — against 12,126 for the NTS prefork arm and
/// 13,027 for ePHPm, which turns them off in its own wrapper. Turning them off is the same call
/// ePHPm makes: `sqlite3_config(SQLITE_CONFIG_MEMSTATUS, 0)`.
///
/// **The call only works before SQLite initializes**, and the engine does not exist here at build
/// time, so the assertion is on the effect rather than on the call: with the statistics off,
/// `sqlite3_memory_used()` stays 0 even with a connection open; with them on, opening one makes it
/// non-zero (61,528 measured for `:memory:`). `sqlite3_memory_used()` is the same symbol
/// `pdo_sqlite` resolves.
///
/// The symbol-level check is Linux-only **and** only in a build that links an engine, because it
/// needs SQLite linked into this test binary: the Linux engine builds link `-lsqlite3` (and
/// `libphp.so` needs `libsqlite3.so.0`), while the Windows engine's `pdo_sqlite.dll` links its own
/// `libsqlite3.dll` that this binary never imports, and a stub build links no engine at all.
///
/// On Windows the engine also bundles no SQLite at all, and nothing loads `pdo_sqlite.dll` by
/// default, so there is no connection to open: the test asserts only that the tuning is compiled
/// out and reports `-1`.
#[test]
#[allow(unsafe_code)]
fn sqlite_memory_statistics_are_disabled_at_startup() {
    if cfg!(windows) {
        // Start the engine before reading the result, so `-1` means "compiled out" rather than
        // "the engine never started".
        let Some(response) = run("sqlite-memstatus", "<?php echo 'ok';") else {
            return;
        };
        assert_eq!(response.outcome, Outcome::Ok, "{}", response.log);
        assert_eq!(
            Engine::sqlite_memstatus_result(),
            -1,
            "the Windows engine has no bundled SQLite, so the tuning must not claim to have run"
        );
        return;
    }

    let Some(response) = run(
        "sqlite-memstatus",
        r#"<?php
$db = new PDO('sqlite::memory:');
echo $db->query('SELECT 1')->fetchColumn() === 1 ? 'ok' : 'no';
"#,
    ) else {
        return;
    };
    assert_eq!(
        response.outcome,
        Outcome::Ok,
        "pdo_sqlite must be usable: {}",
        response.log
    );
    assert_eq!(response.body, b"ok", "{}", response.log);

    let rc = Engine::sqlite_memstatus_result();
    // 0 = off, 21 = SQLITE_MISUSE (SQLite was initialized before engine startup).
    assert_eq!(
        rc, 0,
        "sqlite3_config(SQLITE_CONFIG_MEMSTATUS, 0) must succeed before module startup \
         (21 = SQLITE_MISUSE: SQLite was initialized first; -1 = never ran or no SQLite in this \
         build)"
    );

    // The symbols exist only where an engine is linked: a stub build has no `libphp` and therefore no
    // `-lsqlite3`, so naming them there fails to link the test binary — and the test can never reach
    // this point anyway.
    if cfg!(all(target_os = "linux", php_linked)) {
        // The effect, not the call: 0 with the statistics off, non-zero with them on. These are the
        // same sqlite3_* symbols pdo_sqlite resolves (the engine's libsqlite3, pulled into this
        // binary through libphp).
        unsafe extern "C" {
            fn sqlite3_open(
                filename: *const std::ffi::c_char,
                db: *mut *mut std::ffi::c_void,
            ) -> i32;
            fn sqlite3_close(db: *mut std::ffi::c_void) -> i32;
            fn sqlite3_memory_used() -> i64;
        }
        let mut db = std::ptr::null_mut();
        // SAFETY: plain SQLite C API calls on a private in-memory database; the handle is closed
        // before returning and never shared.
        let (open_rc, used) = unsafe {
            let rc = sqlite3_open(c":memory:".as_ptr(), &raw mut db);
            let used = sqlite3_memory_used();
            sqlite3_close(db);
            (rc, used)
        };
        assert_eq!(open_rc, 0, "sqlite3_open(:memory:)");
        assert_eq!(
            used, 0,
            "SQLite memory statistics are still being tracked; every allocation on every lane takes \
             one process-wide mutex"
        );
    }
}

/// **The request's own deadline is what `max_execution_time` reports, and what fires.**
///
/// This is the per-thread-timer path (ZTS on Linux/FreeBSD, and the NTS host). The shim arms
/// PHP's own timer with the request's budget and mirrors it into the `max_execution_time` INI
/// entry, so `ini_get('max_execution_time')` is the enforced limit rather than the 0 the embed
/// SAPI leaves behind, and `set_time_limit()` from userland still overrides it live. Before
/// this, the shim wrote 0 for every ZTS request (the monitor enforced the real budget privately)
/// so userland saw "no limit" and a request's budget could not be inspected at all.
///
/// Runs a request with a deadline and one with none; the budget must be visible per request,
/// and a `set_time_limit()` inside the request must still take effect (the value and the
/// timer both follow it).
#[test]
fn a_request_reports_the_deadline_it_is_running_under() {
    if !LINKED {
        require_engine_or_skip("this build was made without PHP_SDK_PATH");
        return;
    }

    // The shim's monitor build (ZTS without PHP's per-thread timer: macOS and Windows) keeps
    // `max_execution_time` at 0 deliberately, because the INI table is process-wide there and a
    // request's budget written into it would describe every lane. The monitor enforces the budget
    // privately; publishing it is specific to the per-thread-timer path this test covers.
    if engine_is_thread_safe() && cfg!(any(windows, target_os = "macos")) {
        eprintln!(
            "skip a_request_reports_the_deadline_it_is_running_under: \
             the monitor build keeps max_execution_time at 0"
        );
        return;
    }

    let script = write(
        &scratch("reports-deadline"),
        "index.php",
        r#"<?php
$reported = ini_get('max_execution_time');
set_time_limit(7);
$after = ini_get('max_execution_time');
echo "reported={$reported} after={$after}";
"#,
    );

    let mut request = get(&script);
    request.timeout = Some(30);
    let response = execute_on_engine(&script, &request).expect("request runs");
    assert_eq!(
        response.body, b"reported=30 after=7",
        "the request's own budget must be what ini_get('max_execution_time') reports, and \
         set_time_limit() must still override it live"
    );

    let bare = execute_on_engine(&script, &get(&script)).expect("request runs");
    assert_eq!(
        bare.body, b"reported=0 after=7",
        "a request with no deadline reports 0, not the previous request's budget"
    );
}

/// **A timeout is enforced by PHP's own per-thread timer, so it fires with PHP's fatal and
/// leaves no timer running after the request.**
///
/// This is the other half of the per-thread-timer path. The monitor build keeps PHP's timer off
/// and raises the interrupt from a monitor thread, so a deadline there is delivered by
/// `vm_interrupt`. Here the timer must be armed for the request and disarmed at its end: a
/// second request on the same lane with no deadline must not inherit the first one's timer,
/// and a script that calls `set_time_limit()` must still see PHP enforce it.
///
/// The first request spins under a one-second deadline and times out; the second asks for
/// `ini_get('max_execution_time')` and sleeps past the first request's deadline in userland
/// (`usleep` runs no opcodes the VM could interrupt, and a timer left armed would show up as a
/// timeout when control returned). A third calls `set_time_limit(1)` and spins — userland
/// re-arming must still fire.
#[test]
fn the_php_timer_is_disarmed_at_the_end_of_a_request() {
    if !LINKED {
        require_engine_or_skip("this build was made without PHP_SDK_PATH");
        return;
    }

    let spin = write(
        &scratch("disarm-spin"),
        "index.php",
        "<?php while (true) { }",
    );
    let mut with_deadline = get(&spin);
    with_deadline.timeout = Some(1);
    let spun = execute_on_engine(&spin, &with_deadline).expect("request runs");
    assert_eq!(
        spun.outcome,
        Outcome::Timeout,
        "a one-second deadline must fire"
    );

    let sleeper = write(
        &scratch("disarm-sleep"),
        "index.php",
        r#"<?php
usleep(1200000);
echo ini_get('max_execution_time');
"#,
    );
    let after = execute_on_engine(&sleeper, &get(&sleeper)).expect("request runs");
    assert_eq!(
        after.outcome,
        Outcome::Ok,
        "a request with no deadline must not inherit the previous request's timer"
    );
    assert_eq!(
        after.body, b"0",
        "the deadline must have been disarmed, so max_execution_time is back to 0"
    );

    let self_armed = write(
        &scratch("disarm-self-arm"),
        "index.php",
        "<?php set_time_limit(1); while (true) { }",
    );
    let armed = execute_on_engine(&self_armed, &get(&self_armed)).expect("request runs");
    assert_eq!(
        armed.outcome,
        Outcome::Timeout,
        "set_time_limit(1) from userland must still arm PHP's timer and fire"
    );
}

#[test]
fn a_deferred_request_runs_its_destructors_only_at_finish() {
    // The split lifecycle the module's `vm_execute_deferred` uses: the answer is captured while the
    // request is still open, and an object's destructor — which writes a marker file — does not run
    // until `finish_request()`. If the teardown ran before the response came back there would be no
    // overlap to gain, and if it never ran the file would be missing after the finish.
    if !LINKED {
        require_engine_or_skip("this build was made without PHP_SDK_PATH");
        return;
    }
    if !engine_is_thread_safe() {
        eprintln!(
            "skip a_deferred_request_runs_its_destructors_only_at_finish: this engine is NTS"
        );
        return;
    }
    let dir = scratch("deferred");
    let marker = dir.join("destructed");
    let script = write(
        &dir,
        "index.php",
        &format!(
            r#"<?php
class Marker {{
    public function __destruct() {{ file_put_contents({:?}, 'gone'); }}
}}
$m = new Marker();
echo "body";
"#,
            marker.display().to_string()
        ),
    );
    let request = get(&script);
    let thread = engine().attach().expect("attach");

    // `execute_attached_deferred` leaves the request open; the response is already complete, but
    // PHP's shutdown — destructors included — has not run.
    let response = volucer_php_ffi::execute_attached_deferred(&script, &request)
        .expect("the deferred request runs");
    assert_eq!(
        response.body, b"body",
        "the body is captured before teardown"
    );
    assert!(
        !marker.exists(),
        "a destructor must not have run before the host finished the request"
    );

    assert!(
        volucer_php_ffi::finish_request(),
        "finish_request reports it closed the open request"
    );
    assert!(
        marker.exists(),
        "the destructor must have run by the time finish_request returns"
    );
    assert!(
        !volucer_php_ffi::finish_request(),
        "finish_request is idempotent once no request is open"
    );
    drop(thread);
}

/// A streamed request body backed by an in-memory buffer.
struct StreamBody {
    bytes: Vec<u8>,
    offset: usize,
    error: Option<i32>,
}

impl StreamBody {
    fn new(bytes: &[u8]) -> Self {
        Self {
            bytes: bytes.to_vec(),
            offset: 0,
            error: None,
        }
    }

    fn failing(code: i32) -> Self {
        Self {
            bytes: Vec::new(),
            offset: 0,
            error: Some(code),
        }
    }
}

unsafe extern "C" fn stream_body_read(
    buffer: *mut std::ffi::c_char,
    count: usize,
    context: *mut std::ffi::c_void,
) -> std::ffi::c_long {
    if buffer.is_null() || context.is_null() {
        return -1;
    }
    // SAFETY: `context` is the `StreamBody` kept alive for the call.
    let body = unsafe { &mut *context.cast::<StreamBody>() };
    if let Some(code) = body.error {
        return code as std::ffi::c_long;
    }
    let remaining = body.bytes.len().saturating_sub(body.offset);
    let take = remaining.min(count);
    if take == 0 {
        return 0;
    }
    // SAFETY: `buffer` is writable for `count` bytes.
    let out = unsafe { std::slice::from_raw_parts_mut(buffer.cast::<u8>(), count) };
    out[..take].copy_from_slice(&body.bytes[body.offset..body.offset + take]);
    body.offset += take;
    take as std::ffi::c_long
}

#[test]
fn a_streamed_multipart_body_uses_the_native_upload_api() {
    if !LINKED {
        require_engine_or_skip("a_streamed_multipart_body_uses_the_native_upload_api");
        return;
    }
    if !engine_is_thread_safe() {
        eprintln!("skip a_streamed_multipart_body_uses_the_native_upload_api: needs a ZTS engine");
        return;
    }
    let dir = scratch("streamed-multipart");
    let script = write(
        &dir,
        "upload.php",
        r#"<?php
$target = sys_get_temp_dir() . '/vphp-upload-' . getmypid() . '.txt';
$ok = isset($_FILES['doc']) && $_FILES['doc']['error'] === UPLOAD_ERR_OK && is_uploaded_file($_FILES['doc']['tmp_name']);
$moved = $ok && move_uploaded_file($_FILES['doc']['tmp_name'], $target);
echo json_encode(['field' => $_POST['field'] ?? null, 'ok' => $ok, 'moved' => $moved, 'size' => $_FILES['doc']['size'] ?? null]);
if ($moved) { @unlink($target); }
"#,
    );

    const CONTENT_TYPE: &str = "multipart/form-data; boundary=----vphpboundary";
    let body = concat!(
        "------vphpboundary\r\n",
        "Content-Disposition: form-data; name=\"field\"\r\n\r\n",
        "value\r\n",
        "------vphpboundary\r\n",
        "Content-Disposition: form-data; name=\"doc\"; filename=\"note.txt\"\r\n",
        "Content-Type: text/plain\r\n\r\n",
        "hello upload\r\n",
        "------vphpboundary--\r\n"
    );

    for content_length in [body.len() as i64, -1] {
        let mut state = StreamBody::new(body.as_bytes());
        let source = BodySource {
            read_body: Some(stream_body_read),
            context: (&mut state as *mut StreamBody).cast(),
        };
        let request = Request {
            method: "POST",
            uri: "/upload.php",
            query_string: "",
            content_type: Some(CONTENT_TYPE),
            cookie: None,
            body: &[],
            server: vec![("REQUEST_METHOD", "POST"), ("CONTENT_TYPE", CONTENT_TYPE)],
            timeout: None,
        };
        let thread = engine().attach().expect("thread attaches");
        let response = execute_attached_streaming(&script, &request, content_length, &source)
            .expect("the request runs");
        drop(thread);
        assert_eq!(response.status, 200);
        let text = String::from_utf8_lossy(&response.body);
        assert!(text.contains(r#""field":"value""#), "got {text}");
        assert!(text.contains(r#""ok":true"#), "got {text}");
        assert!(text.contains(r#""moved":true"#), "got {text}");
        assert!(text.contains(r#""size":12"#), "got {text}");
    }
}

#[test]
fn a_body_read_error_is_a_413_without_running_the_script() {
    if !LINKED {
        require_engine_or_skip("a_body_read_error_is_a_413_without_running_the_script");
        return;
    }
    if !engine_is_thread_safe() {
        eprintln!("skip a_body_read_error_is_a_413_without_running_the_script: needs a ZTS engine");
        return;
    }
    let dir = scratch("streamed-body-error");
    let script = write(&dir, "upload.php", "<?php echo 'the script ran';");
    let mut state = StreamBody::failing(-2);
    let source = BodySource {
        read_body: Some(stream_body_read),
        context: (&mut state as *mut StreamBody).cast(),
    };
    const CONTENT_TYPE: &str = "multipart/form-data; boundary=----vphpboundary";
    let request = Request {
        method: "POST",
        uri: "/upload.php",
        query_string: "",
        content_type: Some(CONTENT_TYPE),
        cookie: None,
        body: &[],
        server: vec![("REQUEST_METHOD", "POST"), ("CONTENT_TYPE", CONTENT_TYPE)],
        timeout: None,
    };
    let thread = engine().attach().expect("thread attaches");
    let response =
        execute_attached_streaming(&script, &request, -1, &source).expect("the request runs");
    drop(thread);
    assert_eq!(response.status, 413);
    assert_eq!(response.outcome, Outcome::BodyError);
    let text = String::from_utf8_lossy(&response.body);
    assert!(!text.contains("the script ran"), "got {text}");
}
