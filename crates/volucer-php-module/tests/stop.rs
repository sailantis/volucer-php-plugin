//! Start the engine, run a request, and **stop it** — in a process of its own.
//!
//! Every other suite shares one engine and never stops it, because stopping tears down process-global
//! state that the rest of the binary is still using. That is the right contract for a host and the wrong
//! shape for covering shutdown, and the gap it left was real: `vm_stop` corrupted the heap on Windows and
//! aborted the process, and **no test in this repository could fail**, because nothing ever called it.
//! `examples/direct_load.rs` was believed to cover it. That example did crash — and it was recorded as a
//! second-request bug, because the crash arrived while the example was on its way to shutdown.
//!
//! The corruption was not in shutdown at all: `zend_first_try` around `php_module_startup()` wrote
//! `EG(bailout)` through an `executor_globals_offset` that was still 0, overwriting
//! `SG(known_post_content_types).u.flags` and `.nTableMask`. Shutdown was just the first caller to index
//! that hash. See the note in `engine_start_locked()`. This test still earns its place either way: it is
//! the only thing that runs the shutdown path at all, so it is what would catch a real one.
//!
//! So this is a subprocess test out of necessity rather than for isolation in the abstract: the only way
//! to observe shutdown is to let a process die of it.
//!
//! `VOLUCER_PHP_MODULE` overrides the artifact path, as the conformance suite does.

use std::path::PathBuf;
use std::process::Command;

/// Set in the child so it does not have to rediscover the module, and so the parent knows which half
/// of this file it is running.
const CHILD_MODULE: &str = "VOLUCER_STOP_TEST_MODULE";

/// The two Windows status codes this suite has actually seen from an aborting engine.
#[cfg(windows)]
const STATUS_ACCESS_VIOLATION: i32 = 0xc000_0005u32 as i32;
#[cfg(windows)]
const STATUS_HEAP_CORRUPTION: i32 = 0xc000_0374u32 as i32;

/// The child half: a complete engine lifecycle, ending in `stop`.
///
/// Returns `None` when this process is the test rather than the child, or when the child has nothing
/// to exercise.
fn run_child() -> Option<()> {
    let path = PathBuf::from(std::env::var_os(CHILD_MODULE)?);
    let module = match volucer_module::load(&path) {
        Ok(module) => module,
        Err(volucer_module::ModuleError::NoEngine { message, .. }) => {
            // A stub build has no engine to start, so there is no lifecycle to run and nothing to
            // assert about shutdown. `require_engine_or_skip` decides whether that is allowed: with
            // `VOLUCER_REQUIRE_PHP` set it panics here, which the parent sees as a non-zero exit —
            // otherwise this child exits 0 and the parent reads it as a skip. Without that call a job
            // demanding an engine would see this suite "pass" while the child did nothing.
            volucer_php_ffi::require_engine_or_skip(&message);
            eprintln!("skipped: {message}");
            return None;
        }
        Err(err) => panic!("the child loads the module: {err}"),
    };

    module.start("", None).expect("the child starts the engine");
    // SAFETY: registering this thread before its first request, as the ABI requires.
    let rc = unsafe { (module.functions().thread_attach)() };
    assert_eq!(rc, volucer_module::abi::OK, "vm_thread_attach");

    let dir = std::env::temp_dir().join(format!("volucer-stop-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch dir");
    let script = dir.join("index.php");
    std::fs::write(&script, "<?php echo 'alive';").expect("script");
    let script = script.to_string_lossy().into_owned();

    // A POST, deliberately. The corruption this file was written for lived in the SAPI globals and was
    // first reached through `sapi_read_post_data()`, so a GET-only child would have sailed past it: the
    // request below is the shape that aborted the process, and it is what makes this test able to fail
    // for the reason it exists.
    let view = volucer_module::abi::RequestView::builder()
        .method("POST")
        .uri(&script)
        .content_type("application/x-www-form-urlencoded")
        .body(b"field=value")
        .script(&script)
        .server("REQUEST_METHOD", "POST")
        .server("SCRIPT_FILENAME", &script)
        .build()
        .expect("the request has no NUL");

    let mut raw = volucer_module::abi::AbiResponse::default();
    // SAFETY: `view` is alive for the call and `raw` is a valid, zeroed response.
    let rc = unsafe { (module.functions().execute)(view.as_raw(), &mut raw) };
    assert_eq!(rc, volucer_module::abi::OK, "vm_execute");
    // SAFETY: `execute` filled `raw`, and this is the only place it is freed.
    let response = unsafe { volucer_module::abi::ResponseView::take(module.functions(), &mut raw) };
    assert_eq!(response.status, 200);
    assert_eq!(response.body, b"alive");

    // SAFETY: this thread attached above.
    unsafe { (module.functions().thread_detach)() };

    // The point of the whole file: an engine that is stopped must not take the process with it.
    module.stop().expect("the engine stops");
    let _ = std::fs::remove_dir_all(&dir);
    Some(())
}

#[test]
fn starting_a_request_and_stopping_does_not_abort_the_process() {
    // A child is identified by the variable, not by what `run_child` returned. Returning `None` from a
    // *child* means "nothing to exercise here", and falling through to the parent's body on that would
    // spawn another child — which spawned another, unboundedly. Measured: the suite hung instead of
    // failing, because every link in the chain was waiting for the next one.
    let is_child = std::env::var_os(CHILD_MODULE).is_some();
    let ran = run_child();
    if is_child {
        return;
    }
    assert!(ran.is_none(), "the parent never runs the child's half");

    let Some(module) = module_path() else {
        let reason =
            "no module was built beside the test binary (build -p volucer-php-module with an SDK)";
        volucer_php_ffi::require_engine_or_skip(reason);
        eprintln!("skipped: {reason}");
        return;
    };

    let output = Command::new(std::env::current_exe().expect("current_exe"))
        .env(CHILD_MODULE, &module)
        .output()
        .expect("the child process runs");

    // An abort on Windows arrives as an exit code, not a panic, so this asserts on the status rather
    // than only on `success()`. Both codes seen for this regression are named: the access violation is
    // the one the corrupted hash produces while a POST is being parsed, and the heap corruption is the
    // one it produces when shutdown frees the same hash. A bare "exited with 0xc0000005" would not say
    // why. Off Windows neither code is meaningful, so the assertion speaks for itself.
    #[cfg(windows)]
    let detail = match output.status.code() {
        Some(STATUS_ACCESS_VIOLATION) => {
            "\n0xC0000005 is STATUS_ACCESS_VIOLATION: something read through a pointer the process does \
             not own. During request startup that has meant a corrupted SG(known_post_content_types) \
             mask; see the note in engine_start_locked()."
        }
        Some(STATUS_HEAP_CORRUPTION) => {
            "\n0xC0000374 is STATUS_HEAP_CORRUPTION: something freed a pointer the heap did not own."
        }
        _ => "",
    };
    #[cfg(not(windows))]
    let detail = "";
    assert!(
        output.status.success(),
        "a process that starts and stops the engine must exit normally; it exited with {:?}.{detail}\n\
         stderr:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
}

/// The module beside the test binary, or `VOLUCER_PHP_MODULE`.
///
/// Delegates to the shared search, which also builds the `cdylib` when it is absent — `cargo test`
/// does not build one, so on a clean machine this used to find nothing and skip the only suite that
/// covers shutdown.
fn module_path() -> Option<PathBuf> {
    volucer_php_ffi::module_artifact()
}
