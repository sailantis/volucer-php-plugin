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

use volucer_php_ffi::{require_engine_or_skip, Engine, Error, Outcome, Request, Response, LINKED};

/// The process-wide engine, started by the first test that needs it and never stopped.
///
/// `OnceLock` is what makes "started exactly once, by exactly one thread" true even though the test
/// harness runs these in parallel. Nothing here calls `Engine::stop`: the process is about to exit,
/// and tearing the engine down while another test is mid-request is the very race being avoided.
fn engine() -> &'static Engine {
    static ENGINE: OnceLock<Engine> = OnceLock::new();
    ENGINE.get_or_init(|| Engine::start().expect("engine starts"))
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
    let thread = engine().attach().expect("thread attaches");
    Some(
        thread
            .execute(&script, &get(&script))
            .expect("request runs"),
    )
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

    let thread = engine().attach().expect("thread attaches");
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
    let response = thread.execute(&script, &request).expect("request runs");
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
    assert!(
        Engine::is_thread_safe(),
        "an NTS engine cannot be used this way"
    );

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

    let thread = engine().attach().expect("thread attaches");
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
    let response = thread.execute(&script, &request).expect("request runs");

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
fn a_second_engine_is_refused() {
    if !LINKED {
        require_engine_or_skip("this build was made without PHP_SDK_PATH");
        return;
    }
    // Force the shared engine to exist first, so this is the real check rather than a race with
    // another test's one-time initialisation.
    let _ = engine();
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
