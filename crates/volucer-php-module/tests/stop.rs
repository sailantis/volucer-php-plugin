//! Start the engine, run a request, and **stop it** — in a process of its own.
//!
//! Every other suite shares one engine and never stops it, because stopping tears down process-global
//! state that the rest of the binary is still using. That is the right contract for a host and the wrong
//! shape for covering shutdown, and the gap it left was real: `vm_stop` corrupted the heap on Windows and
//! aborted the process, and **no test in this repository could fail**, because nothing ever called it.
//! `examples/direct_load.rs` was believed to cover it. That example did crash — and it was recorded as a
//! second-request bug, because the crash arrived while the example was on its way to shutdown.
//!
//! So this is a subprocess test out of necessity rather than for isolation in the abstract: the only way
//! to observe shutdown is to let a process die of it.
//!
//! `VOLUCER_PHP_MODULE` overrides the artifact path, as the conformance suite does.

use std::path::PathBuf;
use std::process::Command;

#[cfg(windows)]
const MODULE_NAMES: &[&str] = &["volucer_php.dll"];
#[cfg(target_os = "macos")]
const MODULE_NAMES: &[&str] = &["libvolucer_php.dylib"];
#[cfg(all(unix, not(target_os = "macos")))]
const MODULE_NAMES: &[&str] = &["libvolucer_php.so"];

/// Set in the child so it does not have to rediscover the module, and so the parent knows which half
/// of this file it is running.
const CHILD_MODULE: &str = "VOLUCER_STOP_TEST_MODULE";

/// The child half: a complete engine lifecycle, ending in `stop`.
///
/// Returns `None` when this process is the test rather than the child.
fn run_child() -> Option<()> {
    let path = PathBuf::from(std::env::var_os(CHILD_MODULE)?);
    let module = volucer_module::load(&path).expect("the child loads the module");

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

    let view = volucer_module::abi::RequestView::builder()
        .method("GET")
        .uri(&script)
        .body(b"")
        .script(&script)
        .server("REQUEST_METHOD", "GET")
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
    if run_child().is_some() {
        return;
    }

    let Some(module) = module_path() else {
        eprintln!(
            "skipped: no module was built beside the test binary (build -p volucer-php-module with an SDK)"
        );
        return;
    };

    let output = Command::new(std::env::current_exe().expect("current_exe"))
        .env(CHILD_MODULE, &module)
        .output()
        .expect("the child process runs");

    // An abort on Windows arrives as an exit code, not a panic, so this asserts on the status rather
    // than only on `success()`. The heap-corruption code is named because it is the specific regression
    // this file exists for, and a bare "exited with 0xc0000374" would not say why.
    let detail = if output.status.code() == Some(0xc000_0374u32 as i32) {
        "\n0xC0000374 is STATUS_HEAP_CORRUPTION: something freed a pointer the heap did not own."
    } else {
        ""
    };
    assert!(
        output.status.success(),
        "a process that starts and stops the engine must exit normally; it exited with {:?}.{detail}\n\
         stderr:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
}

/// The module beside the test binary, or `VOLUCER_PHP_MODULE`.
fn module_path() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("VOLUCER_PHP_MODULE") {
        let path = PathBuf::from(path);
        return path.is_file().then_some(path);
    }
    let mut dir = std::env::current_exe().ok()?;
    dir.pop();
    if dir.file_name().is_some_and(|name| name == "deps") {
        dir.pop();
    }
    MODULE_NAMES
        .iter()
        .map(|name| dir.join(name))
        .find(|candidate| candidate.is_file())
}
