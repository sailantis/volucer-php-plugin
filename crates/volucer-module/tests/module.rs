//! The loader, against the module this repository builds.
//!
//! These tests load `volucer_php` through [`volucer_module::load`] and drive it with the *safe* views
//! ([`RequestView`], [`ResponseView`]) rather than the raw structs. That combination is the point: the
//! loader's job is to make a C ABI safe enough for a backend to use, so a test that assembled raw
//! structs by hand would be testing the escape hatch instead of the contract.
//!
//! # Engine-less builds
//!
//! `load` refuses a module that reports no engine, so the file-level cases (missing, malformed,
//! unlinked) run everywhere and the request cases skip with a printed reason. The skip is visible; it
//! is never a pass.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use volucer_module::abi::{RequestView, ResponseView};
use volucer_module::{abi, load, ModuleError};

/// The artifact names valid on the *current* platform, most likely first.
///
/// Only names this platform can actually load are listed. A workspace shared between Windows and WSL
/// leaves both `volucer_php.dll` and `libvolucer_php.so` in `target/debug`, and a list that offered
/// the foreign name as a fallback picked it and reported `LoadLibraryExW` error 193 — "not a valid
/// Win32 application" — which reads like a broken module rather than a stale file from the other
/// platform. A host must not load another platform's binary at all, so the list does not offer one.
#[cfg(windows)]
const MODULE_NAMES: &[&str] = &["volucer_php.dll"];
#[cfg(target_os = "macos")]
const MODULE_NAMES: &[&str] = &["libvolucer_php.dylib"];
#[cfg(all(unix, not(target_os = "macos")))]
const MODULE_NAMES: &[&str] = &["libvolucer_php.so"];

/// Find the module the workspace has built, beside this test binary.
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
    for name in MODULE_NAMES {
        let candidate = dir.join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

/// Skip with a printed reason when there is no usable module.
///
/// A macro rather than a helper because each caller has to `return` from its own scope.
macro_rules! require_module {
    ($test:literal) => {
        match module_loadable() {
            Ok(module) => module,
            Err(reason) => {
                eprintln!("skip {}: {reason}", $test);
                return;
            }
        }
    };
}

/// Load the module, or say why it cannot be used.
///
/// # Why one shared, started module
///
/// The module allows one engine per process, and the engine must be started on the thread that will
/// stop it. libtest runs each test on its own thread, so a test that called `start` itself would make
/// that thread the engine's owner and then let it exit — which is exactly the failure the module's
/// own suite was rewritten to avoid. Measured here too: run in parallel with a per-test start, four
/// of nine cases failed with `vm_execute` returning `ERR_NOT_STARTED`.
///
/// So the engine is started once, on a dedicated owner thread that parks for the process's life, and
/// every test shares that module. A test that needs the pre-start state says so rather than assuming
/// it has one.
fn module_loadable() -> Result<&'static volucer_module::LoadedModule, String> {
    static MODULE: std::sync::OnceLock<Result<volucer_module::LoadedModule, String>> =
        std::sync::OnceLock::new();

    let loaded = MODULE.get_or_init(|| {
        let Some(path) = module_path() else {
            return Err(
                "no module was built beside the test binary (build -p volucer-php-module)"
                    .to_string(),
            );
        };
        match load(&path) {
            Ok(module) => Ok(module),
            // A stub module is a refusal `load` is *supposed* to make, and the test binary may well
            // be built without an SDK. That is a skip, not a failure — but it says so.
            Err(ModuleError::NoEngine { .. }) => {
                Err(format!("{} was built without a PHP engine", path.display()))
            }
            Err(err) => Err(format!("{}: {err}", path.display())),
        }
    });

    loaded.as_ref().map_err(Clone::clone)
}

/// Start the engine once, on a thread that outlives every test.
///
/// The ABI requires `vm_start` and `vm_stop` on the same thread. Parking an owner thread is how a
/// host satisfies that on a thread it does not control, and it is what the module's own suite does
/// for the same reason.
fn engine_started(module: &'static volucer_module::LoadedModule) {
    static STARTED: std::sync::OnceLock<Result<(), String>> = std::sync::OnceLock::new();

    let outcome = STARTED.get_or_init(|| {
        let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Result<(), String>>();
        std::thread::Builder::new()
            .name("php-engine-owner".to_string())
            .spawn(move || {
                let result: Result<(), String> =
                    module.start("", None).map_err(|err| err.to_string());
                let failed = result.is_err();
                let _ = ready_tx.send(result);
                if failed {
                    return;
                }
                loop {
                    std::thread::park();
                }
            })
            .expect("spawn the engine owner thread");

        match ready_rx.recv() {
            Ok(Ok(())) => Ok(()),
            Ok(Err(err)) => Err(err.to_string()),
            Err(_) => Err("the engine owner thread died before reporting".to_string()),
        }
    });

    if let Err(reason) = outcome {
        panic!("the engine did not start: {reason}");
    }
}

/// Attach the calling thread for the duration of a test.
///
/// A guard, because detaching is not optional: a thread that exits while still registered leaves the
/// engine holding a registration for memory that is about to be freed.
struct Attached<'a> {
    module: &'a volucer_module::LoadedModule,
}

impl Drop for Attached<'_> {
    fn drop(&mut self) {
        // SAFETY: this thread attached, and detaches exactly once, here.
        unsafe { (self.module.functions().thread_detach)() };
    }
}

fn attach(module: &volucer_module::LoadedModule) -> Attached<'_> {
    // SAFETY: registering before the first request on this thread, as the ABI requires.
    let rc = unsafe { (module.functions().thread_attach)() };
    assert_eq!(rc, abi::OK, "vm_thread_attach: {}", module.last_error());
    Attached { module }
}

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("volucer-module-{name}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Run one request through the safe views.
fn run(
    module: &volucer_module::LoadedModule,
    script: &std::path::Path,
    method: &str,
    body: &[u8],
    content_type: Option<&str>,
) -> ResponseView {
    let script = script.to_string_lossy().into_owned();
    let mut builder = RequestView::builder()
        .method(method)
        .uri(&script)
        .body(body)
        .script(&script)
        .server("REQUEST_METHOD", method)
        .server("SCRIPT_FILENAME", &script)
        .server("SERVER_PROTOCOL", "HTTP/1.1");
    if let Some(content_type) = content_type {
        builder = builder.content_type(content_type);
    }
    let view = builder.build().expect("the request has no NUL");

    let mut raw = abi::AbiResponse::default();
    // SAFETY: `view` is alive for the whole call, and `raw` is a valid, zeroed response.
    let rc = unsafe { (module.functions().execute)(view.as_raw(), &mut raw) };
    assert_eq!(
        rc,
        abi::OK,
        "vm_execute failed ({rc}): {}",
        module.last_error()
    );
    // SAFETY: `execute` filled `raw`, and this is the only place it is freed.
    unsafe { ResponseView::take(module.functions(), &mut raw) }
}

// ---------------------------------------------------------------------------
// File-level cases: these run everywhere
// ---------------------------------------------------------------------------

#[test]
fn a_missing_module_names_the_path_it_could_not_open() {
    let err = load(std::path::Path::new("/nonexistent/libvolucer_php.so")).unwrap_err();
    assert!(matches!(err, ModuleError::Open { .. }), "{err:?}");
    assert!(
        err.to_string().contains("/nonexistent/libvolucer_php.so"),
        "the error must name the path, got {err}"
    );
}

#[test]
fn a_file_that_is_not_a_shared_object_is_refused_at_open() {
    let dir = scratch("not-a-library");
    let path = dir.join("not-a-library.so");
    std::fs::write(&path, b"not an ELF or PE image").unwrap();

    let err = load(&path).unwrap_err();
    assert!(
        matches!(err, ModuleError::Open { .. }),
        "a malformed image must fail at open, got {err:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_stub_module_is_refused_with_a_reason_that_says_so() {
    // The module this binary is beside may be a stub (no SDK at build time). If it is a real one,
    // this test skips — the refusal it describes is exercised by `load` refusing an unlinked module,
    // which needs a stub build to observe.
    let Some(path) = module_path() else {
        eprintln!("skip a_stub_module_is_refused_with_a_reason_that_says_so: no module built");
        return;
    };
    match load(&path) {
        Ok(module) => eprintln!(
            "skip a_stub_module_is_refused_with_a_reason_that_says_so: {} has an engine ({})",
            path.display(),
            module.identity().version
        ),
        Err(ModuleError::NoEngine { message, .. }) => {
            // The whole point: an operator reading this must learn that the *build* has no
            // interpreter, not that a deployment is misconfigured.
            assert!(
                message.contains("without a"),
                "the refusal must explain itself, got {message}"
            );
        }
        Err(err) => panic!("expected a no-engine refusal, got {err:?}"),
    }
}

#[test]
fn a_loaded_module_reports_its_language_and_version() {
    let module = require_module!("a_loaded_module_reports_its_language_and_version");
    let identity = module.identity();
    assert_eq!(identity.language, "php");
    assert!(!identity.version.is_empty());
    assert!(identity.linked, "load refuses an unlinked module");
    assert!(identity.thread_safe, "load refuses a non-ZTS module");
    assert!(
        identity.module_api > 0,
        "the Zend module API must be reported so an extension can be checked against it"
    );
}

// ---------------------------------------------------------------------------
// Request cases: these need an engine
// ---------------------------------------------------------------------------

#[test]
fn a_request_runs_through_the_safe_views() {
    let module = require_module!("a_request_runs_through_the_safe_views");
    engine_started(module);
    let _attached = attach(module);

    let dir = scratch("request");
    let script = dir.join("index.php");
    std::fs::write(
        &script,
        "<?php\nheader('Content-Type: text/plain');\nheader('X-Test: one');\n\
         http_response_code(202);\necho 'body';\n",
    )
    .unwrap();

    let response = run(module, &script, "GET", b"", None);
    assert_eq!(response.status, 202);
    assert_eq!(response.body, b"body");
    assert_eq!(response.header("x-test"), Some("one"));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_request_body_crosses_without_a_copy_surviving_it() {
    let module = require_module!("a_request_body_crosses_without_a_copy_surviving_it");
    engine_started(module);
    let _attached = attach(module);

    let dir = scratch("body");
    let script = dir.join("body.php");
    std::fs::write(
        &script,
        "<?php\nheader('Content-Type: text/plain');\n\
         echo strtoupper(file_get_contents('php://input'));\n",
    )
    .unwrap();

    let response = run(module, &script, "POST", b"a body", Some("text/plain"));
    assert_eq!(response.body, b"A BODY");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn exit_is_an_outcome_rather_than_an_error() {
    let module = require_module!("exit_is_an_outcome_rather_than_an_error");
    engine_started(module);
    let _attached = attach(module);

    let dir = scratch("exit");
    let script = dir.join("exit.php");
    std::fs::write(
        &script,
        "<?php\nhttp_response_code(204);\necho 'bye';\nexit;\n",
    )
    .unwrap();

    let response = run(module, &script, "GET", b"", None);
    assert_eq!(
        response.outcome,
        abi::OUTCOME_EXIT,
        "exit() must be an outcome; the loader returned OK because a response exists"
    );
    assert_eq!(response.status, 204);
    assert_eq!(response.body, b"bye");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_second_start_is_refused_by_the_module() {
    let module = require_module!("a_second_start_is_refused_by_the_module");
    engine_started(module);
    let _attached = attach(module);

    // The loader does not paper over this: one engine per process is the module's rule, and a host
    // that tried twice must see the module's own answer rather than a silent second engine.
    let second = module.start("", None);
    assert!(second.is_err(), "a second start must fail, got {second:?}");
}

#[test]
fn lanes_run_in_parallel_through_one_module() {
    let module = require_module!("lanes_run_in_parallel_through_one_module");
    engine_started(module);
    let _attached = attach(module);

    let dir = scratch("parallel");
    let script = dir.join("sleep.php");
    std::fs::write(
        &script,
        "<?php\nusleep(100000);\nheader('Content-Type: text/plain');\necho 'lane';\n",
    )
    .unwrap();

    let started = Instant::now();
    let bodies: Vec<Vec<u8>> = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..4)
            .map(|_| {
                let script = script.clone();
                scope.spawn(move || {
                    // Each lane registers itself, which is exactly the contract a backend has to
                    // honour: the loader cannot do it for them, because registration is per-thread.
                    let _lane = attach(module);
                    run(module, &script, "GET", b"", None).body
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|handle| handle.join().expect("lane"))
            .collect()
    });
    let elapsed = started.elapsed();

    assert_eq!(bodies, vec![b"lane".to_vec(); 4]);
    // Four 100 ms requests on four lanes take roughly one sleep. The bound is loose because CI is
    // slow; the claim is about parallelism, not about a number.
    assert!(
        elapsed < Duration::from_millis(350),
        "four lanes took {elapsed:?}, so they did not run in parallel"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
